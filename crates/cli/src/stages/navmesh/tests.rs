//! Tests of the navmesh stage. Every scene is synthetic: flat ADTs behind fake collision inputs, baked through
//! [`bake_map`] on the reduced settings of the testkit (400 cells per ADT edge, four sub-tiles per edge).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use bakers::collision::ObjectTile;
use bakers::walk::read_wwlk_header;
use bakers::world::{LAYOUT, placement_of};
use navmesh::audit::BorderReport;
use navmesh::index::{AdtEntry, AdtStatus, FailureKind, NavIndex, WalkIndex};
use navmesh::{AdtKey, SubtileKey};
use routedata::curated::{Elevator, EndsSource, Estimated, Names};
use serde_json::Value;
use wowread::m2::MddfEntry;
use wowread::world_frame::{AdtCoord, ModelRef};

use super::dump::{input_obj, navmesh_obj, paints_obj};
use super::explain::diff_manifest;
use super::plan::{Manifest, manifest_json, parse_manifest, plan_adts};
use super::publish::current_of;
use super::report::{AdtReport, AdtRow, IslandsReport, RunInfo, WhpaReport, report_json};
use super::testkit::{
    Capture, Captured, FLOOR_Z, MAP_ID, ROW, SQUARE, Scene, TestInputs, UNPLACED_MAP_ID,
    file_names, link_anchor, link_in, obj0_key, root_key,
};
use super::verify::{VerifyEvent, VerifyOutcome, unlinked_verdict, verify_adt};
use super::{
    MapOutcome, bake_map, bake_threads, build_map_index, combine, links_of, log_verify,
    parse_adt_token, parse_adt_tokens, usage_problems,
};
use crate::cli::{MapScope, NavmeshArgs};
use crate::collision_inputs::CacheStats;
use crate::error::CliError;
use crate::settings::Settings;

/// The tile at the start of the row.
const WEST: AdtCoord = ROW[0];
/// The tile in the middle of the row.
const MIDDLE: AdtCoord = ROW[1];
/// The tile at the end of the row.
const EAST: AdtCoord = ROW[2];

/// Bakes a scene once and captures the events of the calling thread.
///
/// # Arguments
///
/// * `scene` - The scene.
///
/// # Returns
///
/// The result of the run and the events.
fn run_scene(scene: &Scene) -> (Result<MapOutcome, CliError>, Vec<Captured>) {
    Capture::run(|| bake_map(&scene.ctx()))
}

/// Bakes a scene and requires the run to finish.
///
/// # Arguments
///
/// * `scene` - The scene.
///
/// # Returns
///
/// The outcome and the events.
fn bake_ok(scene: &Scene) -> (MapOutcome, Vec<Captured>) {
    let (result, events) = run_scene(scene);
    (result.expect("the run finishes"), events)
}

/// The ADTs that the events say were baked or found empty in the run.
///
/// # Arguments
///
/// * `events` - The captured events.
///
/// # Returns
///
/// The `(ax, ay)` pairs.
fn rebaked(events: &[Captured]) -> BTreeSet<(u8, u8)> {
    events
        .iter()
        .filter(|event| event.event == "navmesh.adt.baked" || event.event == "navmesh.adt.empty")
        .map(|event| {
            let number = |name: &str| event.fields[name].parse::<u8>().expect("a number");
            (number("ax"), number("ay"))
        })
        .collect()
}

/// The pair of an ADT.
///
/// # Arguments
///
/// * `tile` - The tile.
///
/// # Returns
///
/// `(ax, ay)`.
fn pair(tile: AdtCoord) -> (u8, u8) {
    (tile.x, tile.y)
}

/// Whether a run logged an event.
///
/// # Arguments
///
/// * `events` - The captured events.
/// * `name` - The event name.
///
/// # Returns
///
/// True when the event appears.
fn logged(events: &[Captured], name: &str) -> bool {
    events.iter().any(|event| event.event == name)
}

/// Reads the nav index of a scene.
///
/// # Arguments
///
/// * `scene` - The scene.
///
/// # Returns
///
/// The parsed index.
fn nav_index(scene: &Scene) -> NavIndex {
    let bytes = fs::read(scene.nav_dir().join("index.json")).expect("the nav index exists");
    NavIndex::parse(&bytes).expect("the nav index is valid")
}

/// Reads the walk index of a scene.
///
/// # Arguments
///
/// * `scene` - The scene.
///
/// # Returns
///
/// The parsed index.
fn walk_index(scene: &Scene) -> WalkIndex {
    let bytes = fs::read(scene.walk_dir().join("index.json")).expect("the walk index exists");
    WalkIndex::parse(&bytes).expect("the walk index is valid")
}

/// Finds the entry of a tile.
///
/// # Arguments
///
/// * `index` - The index.
/// * `tile` - The tile.
///
/// # Returns
///
/// The entry.
fn entry_of(index: &NavIndex, tile: AdtCoord) -> &AdtEntry {
    index
        .adts
        .iter()
        .find(|entry| entry.ax == tile.x && entry.ay == tile.y)
        .expect("the tile has an entry")
}

/// The file names of the `t/` folder of a scene.
///
/// # Arguments
///
/// * `scene` - The scene.
///
/// # Returns
///
/// The names, sorted.
fn tile_files(scene: &Scene) -> Vec<String> {
    file_names(&scene.nav_dir().join("t"))
}

/// A curated elevator whose ends sit on the floor of a tile.
///
/// # Arguments
///
/// * `wait_s` - The wait time, which the geometry hash must ignore.
///
/// # Returns
///
/// The elevator of [`MAP_ID`] with id 7.
fn elevator(wait_s: f64) -> Elevator {
    let (x, y) = link_anchor(WEST);
    let at = |side: f32| [f64::from(x), f64::from(y + side), f64::from(FLOOR_Z)];
    Elevator {
        link_id: 7,
        key: "test-lift".to_owned(),
        names: Names {
            en: "Test lift".to_owned(),
            es: "Ascensor de prueba".to_owned(),
        },
        map_id: MAP_ID,
        bottom: at(-10.0),
        top: at(10.0),
        radius_yd: 1.0,
        bidirectional: true,
        ride_s: Estimated {
            value: 20.0,
            is_estimated: true,
        },
        wait_s: Estimated {
            value: wait_s,
            is_estimated: true,
        },
        ends_source: EndsSource::Estimate,
    }
}

/// Requires that no ADT of the index failed, printing every failure otherwise.
///
/// # Arguments
///
/// * `scene` - The scene that was baked.
fn assert_no_failures(scene: &Scene) {
    let failures: Vec<String> = nav_index(scene)
        .adts
        .iter()
        .filter_map(|entry| match &entry.status {
            AdtStatus::Failed(failure) => Some(format!("{}_{}: {failure:?}", entry.ax, entry.ay)),
            _ => None,
        })
        .collect();
    assert!(failures.is_empty(), "failed tiles: {failures:?}");
}

#[test]
fn the_first_run_writes_tiles_islands_and_both_indexes_in_order() {
    let scene = Scene::new(&ROW);

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.skipped, outcome.failed), (3, 0, 0));
    let index = nav_index(&scene);
    assert_eq!(index.adts.len(), 3);
    let named: Vec<String> = index
        .adts
        .iter()
        .filter_map(|entry| match &entry.status {
            AdtStatus::Baked(baked) => Some(baked.file.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(named.len(), 3);
    for name in &named {
        assert!(scene.nav_dir().join(name).is_file(), "{name} exists");
    }
    assert!(scene.nav_dir().join(&index.islands.file).is_file());
    let whpa = index
        .whpa
        .as_ref()
        .expect("the nav index names a WHPA file");
    assert!(scene.nav_dir().join(&whpa.file).is_file());
    assert!(whpa.portals > 0, "3-ADT row must produce border portals");
    assert!(whpa.edges > 0, "middle ADT must produce intra-ADT edges");
    let walk = walk_index(&scene);
    assert_eq!(walk.cells.len(), 3);
    assert_eq!(walk.nav_generation, index.generation);
    for cell in &walk.cells {
        let file = cell.file.as_ref().expect("a baked cell has a file");
        assert!(scene.walk_dir().join(&file.name).is_file());
    }
    let order: Vec<&str> = events
        .iter()
        .map(|event| event.event.as_str())
        .filter(|name| matches!(*name, "navmesh.index.published" | "navmesh.walk.published"))
        .collect();
    assert_eq!(order, ["navmesh.index.published", "navmesh.walk.published"]);
    assert!(scene.nav_dir().join("report.json").is_file());
    assert!(!scene.nav_dir().join(".lock").exists());
}

#[test]
fn a_second_run_with_unchanged_inputs_publishes_nothing() {
    let scene = Scene::new(&ROW);
    bake_ok(&scene);
    let before = fs::read(scene.nav_dir().join("index.json")).unwrap();

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.skipped), (0, 3));
    assert!(logged(&events, "navmesh.index.unchanged"));
    assert!(!logged(&events, "navmesh.index.published"));
    assert!(rebaked(&events).is_empty());
    assert_eq!(
        fs::read(scene.nav_dir().join("index.json")).unwrap(),
        before
    );
    assert!(!scene.nav_dir().join("index.prev.json").exists());
}

#[test]
fn a_changed_neighbour_key_rebakes_the_neighbour_and_not_a_distant_tile() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let first_bytes = fs::read(scene.nav_dir().join("index.json")).unwrap();
    scene.edit(EAST, |spec| spec.revision = 1);

    let (outcome, events) = bake_ok(&scene);

    let expected: BTreeSet<(u8, u8)> = [pair(MIDDLE), pair(EAST)].into();
    assert_eq!(rebaked(&events), expected);
    assert_eq!(outcome.skipped, 1);
    let prev = fs::read(scene.nav_dir().join("index.prev.json")).unwrap();
    assert_eq!(prev, first_bytes);
}

#[test]
fn a_moved_link_end_rebakes_only_the_tiles_whose_bordered_box_holds_an_end() {
    let mut scene = Scene::new(&ROW);
    scene.links = vec![link_in(1, WEST, FLOOR_Z, FLOOR_Z)];
    bake_ok(&scene);
    assert_no_failures(&scene);
    assert_eq!(nav_index(&scene).links.len(), 1);
    scene.links = vec![link_in(1, EAST, FLOOR_Z, FLOOR_Z)];

    let (_, events) = bake_ok(&scene);

    let expected: BTreeSet<(u8, u8)> = [pair(WEST), pair(EAST)].into();
    assert_eq!(rebaked(&events), expected);
    let index = nav_index(&scene);
    assert_eq!(index.links.len(), 1);
    assert_eq!(index.links[0].adts.len(), 1);
    assert_eq!(index.links[0].adts[0].ax, EAST.x);
}

#[test]
fn a_changed_wait_time_rebakes_nothing() {
    let mut scene = Scene::new(&ROW);
    scene.links = links_of(MAP_ID, &[elevator(30.0)]);
    bake_ok(&scene);
    assert_no_failures(&scene);
    scene.links = links_of(MAP_ID, &[elevator(95.0)]);

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.skipped), (0, 3));
    assert!(rebaked(&events).is_empty());
}

#[test]
fn listing_misses_bake_every_selected_tile() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    scene.listing_misses = 2;

    let (outcome, events) = bake_ok(&scene);

    assert_eq!(outcome.baked, 3);
    assert!(logged(&events, "navmesh.listing_misses"));
}

#[test]
fn adts_flag_bakes_only_those_tiles_and_leaves_the_other_entries_unchanged() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let before = nav_index(&scene);
    scene.edit(WEST, |spec| spec.revision = 1);
    scene.flags.adts = vec![EAST];

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.skipped), (0, 1));
    assert!(rebaked(&events).is_empty());
    let after = nav_index(&scene);
    assert_eq!(entry_of(&before, WEST), entry_of(&after, WEST));
    assert_eq!(entry_of(&before, MIDDLE), entry_of(&after, MIDDLE));
}

#[test]
fn an_adts_entry_outside_the_wdt_is_one_usage_error_naming_every_missing_tile() {
    let mut scene = Scene::new(&ROW);
    scene.flags.adts = vec![AdtCoord { x: 40, y: 40 }, AdtCoord { x: 41, y: 41 }];

    let (result, _) = run_scene(&scene);

    let error = result.unwrap_err();
    let CliError::Usage(text) = &error else {
        panic!("expected a usage error, got {error:?}");
    };
    assert!(text.contains("40_40") && text.contains("41_41"), "{text}");
    assert_eq!(crate::exit_code(&error), 2);
    assert!(!scene.nav_dir().exists());
}

#[test]
fn threads_one_and_four_write_identical_files() {
    let mut single = Scene::new(&SQUARE);
    single.threads = 1;
    let mut many = Scene::new(&SQUARE);
    many.threads = 4;

    bake_ok(&single);
    bake_ok(&many);

    let (first, second) = (nav_index(&single), nav_index(&many));
    assert_eq!(first.generation, second.generation);
    assert_eq!(first.islands, second.islands);
    let compare = |sub: &str, one: PathBuf, other: PathBuf| {
        let names = file_names(&one);
        assert_eq!(names, file_names(&other), "{sub} names");
        for name in &names {
            if name == "index.json" || name == "report.json" {
                continue;
            }
            assert_eq!(
                fs::read(one.join(name)).unwrap(),
                fs::read(other.join(name)).unwrap(),
                "{sub}/{name}"
            );
        }
    };
    compare("t", single.nav_dir().join("t"), many.nav_dir().join("t"));
    compare("nav", single.nav_dir(), many.nav_dir());
    compare("walk", single.walk_dir(), many.walk_dir());
    assert_eq!(
        fs::read(single.walk_dir().join("index.json")).unwrap(),
        fs::read(many.walk_dir().join("index.json")).unwrap()
    );
}

#[test]
fn a_link_end_above_the_floor_fails_the_holding_tile_with_link_unattached() {
    let mut scene = Scene::new(&ROW);
    scene.links = vec![link_in(3, MIDDLE, FLOOR_Z + 2.0, FLOOR_Z)];

    let (result, events) = run_scene(&scene);

    let outcome = result.expect("the run publishes");
    assert_eq!((outcome.baked, outcome.failed), (2, 1));
    let index = nav_index(&scene);
    let AdtStatus::Failed(failure) = &entry_of(&index, MIDDLE).status else {
        panic!("the middle tile should have failed");
    };
    assert_eq!(failure.kind, FailureKind::LinkUnattached);
    assert!(failure.detail.starts_with("link 3 "), "{}", failure.detail);
    assert!(
        index.links.is_empty(),
        "a link of a failed tile is not named"
    );
    let named: BTreeSet<String> = index
        .adts
        .iter()
        .filter_map(|entry| match &entry.status {
            AdtStatus::Baked(baked) => Some(baked.file.trim_start_matches("t/").to_owned()),
            _ => None,
        })
        .collect();
    let on_disk: BTreeSet<String> = tile_files(&scene).into_iter().collect();
    assert_eq!(named, on_disk, "only the files the index names are left");
    let walk = walk_index(&scene);
    let cell = walk
        .cells
        .iter()
        .find(|cell| cell.ax == MIDDLE.x)
        .expect("the failed tile has a cell");
    assert!(cell.file.is_none());
    let walk_files = file_names(&scene.walk_dir())
        .into_iter()
        .filter(|name| name.ends_with("wwlk"))
        .count();
    assert_eq!(walk_files, 2);
    assert!(logged(&events, "navmesh.link.unattached"));
    let combined = combine(vec![Ok(outcome)]).unwrap_err();
    assert_eq!(crate::exit_code(&combined), 3);
}

#[test]
fn an_unreadable_tile_fails_with_kind_gather_and_exits_three() {
    let mut scene = Scene::new(&ROW);
    scene.edit(EAST, |spec| spec.unreadable = true);

    let (outcome, _) = bake_ok(&scene);

    assert!(outcome.failed >= 1);
    let index = nav_index(&scene);
    let AdtStatus::Failed(failure) = &entry_of(&index, EAST).status else {
        panic!("the unreadable tile should have failed");
    };
    assert_eq!(failure.kind, FailureKind::Gather);
    let error = combine(vec![Ok(outcome)]).unwrap_err();
    assert!(matches!(error, CliError::NavmeshAdtFailures { .. }));
    assert_eq!(crate::exit_code(&error), 3);
}

#[test]
fn a_held_lock_exits_one_naming_the_holder_and_break_lock_clears_it() {
    let mut scene = Scene::new(&ROW);
    fs::create_dir_all(scene.nav_dir()).unwrap();
    let holder = "fedcba9876543210fedcba9876543210";
    let content =
        format!("{{\"startedAt\":\"2026-01-01T00:00:00.000+00:00\",\"traceId\":\"{holder}\"}}");
    fs::write(scene.nav_dir().join(".lock"), content).unwrap();

    let (result, events) = run_scene(&scene);

    let error = result.unwrap_err();
    let CliError::Navmesh(text) = &error else {
        panic!("expected a navmesh error, got {error:?}");
    };
    assert!(
        text.contains(holder) && text.contains("--break-lock"),
        "{text}"
    );
    assert_eq!(crate::exit_code(&error), 1);
    let held = events
        .iter()
        .find(|event| event.event == "navmesh.lock.held")
        .expect("the held lock is logged");
    assert_eq!(held.fields["holder_trace_id"], holder);
    assert!(!scene.nav_dir().join("index.json").exists());
    scene.flags.break_lock = true;

    let (outcome, _) = bake_ok(&scene);

    assert_eq!(outcome.baked, 3);
    assert!(!scene.nav_dir().join(".lock").exists());
}

#[test]
fn an_invalid_index_exits_one_and_force_bakes_from_scratch() {
    let mut scene = Scene::new(&ROW);
    fs::create_dir_all(scene.nav_dir()).unwrap();
    fs::write(
        scene.nav_dir().join("index.json"),
        b"{\"not\":\"an index\"}",
    )
    .unwrap();

    let (result, _) = run_scene(&scene);

    let error = result.unwrap_err();
    assert!(matches!(error, CliError::Navmesh(_)), "{error:?}");
    assert_eq!(crate::exit_code(&error), 1);
    assert!(!scene.nav_dir().join(".lock").exists());
    scene.flags.force = true;

    let (outcome, events) = bake_ok(&scene);

    assert_eq!(outcome.baked, 3);
    assert!(logged(&events, "navmesh.index.invalid"));
    assert_eq!(nav_index(&scene).adts.len(), 3);
}

#[test]
fn a_dry_run_writes_nothing_and_takes_no_lock() {
    let mut scene = Scene::new(&ROW);
    scene.flags.dry_run = true;

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.skipped), (3, 0));
    assert!(outcome.generation.is_none());
    assert!(!scene.nav_dir().exists());
    assert!(!scene.walk_dir().exists());
    assert!(!logged(&events, "navmesh.index.published"));
}

/// Runs `--dry-run` through [`bake_map`] and parses what it printed.
///
/// # Arguments
///
/// * `scene` - The scene; its dry-run flag is restored.
///
/// # Returns
///
/// The JSON the run printed for the map.
fn dry_run_output(scene: &mut Scene) -> Value {
    scene.dry_run_bytes.lock().unwrap().clear();
    scene.flags.dry_run = true;
    let (result, _) = run_scene(scene);
    scene.flags.dry_run = false;
    result.expect("the dry run finishes");
    let bytes = scene.dry_run_bytes.lock().unwrap().clone();
    serde_json::from_slice(&bytes).expect("the dry run printed JSON")
}

/// Reads the `adts` of a dry-run output as `(ax, ay, action, reason)`.
///
/// # Arguments
///
/// * `output` - The printed JSON.
///
/// # Returns
///
/// One tuple per ADT, in printed order.
fn dry_run_rows(output: &Value) -> Vec<(u64, u64, String, String)> {
    output["adts"]
        .as_array()
        .expect("an adts array")
        .iter()
        .map(|adt| {
            (
                adt["ax"].as_u64().unwrap(),
                adt["ay"].as_u64().unwrap(),
                adt["action"].as_str().unwrap().to_owned(),
                adt["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_dry_run_prints_bake_new_on_an_empty_folder_and_skip_unchanged_after_a_bake() {
    let mut scene = Scene::new(&SQUARE);

    let before = dry_run_output(&mut scene);

    assert_eq!(before["mapId"], MAP_ID);
    let rows = dry_run_rows(&before);
    let order: Vec<(u64, u64)> = rows.iter().map(|row| (row.0, row.1)).collect();
    assert_eq!(order, [(32, 32), (33, 32), (32, 33), (33, 33)]);
    assert!(rows.iter().all(|row| row.2 == "bake" && row.3 == "new"));
    assert!(!scene.nav_dir().exists());
    bake_ok(&scene);

    let after = dry_run_rows(&dry_run_output(&mut scene));

    assert_eq!(after.len(), 4);
    assert!(
        after
            .iter()
            .all(|row| row.2 == "skip" && row.3 == "unchanged")
    );
}

#[test]
fn stale_files_nobody_names_are_collected_and_previous_index_files_stay_one_run() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let old_east = match &entry_of(&nav_index(&scene), EAST).status {
        AdtStatus::Baked(baked) => baked.file.clone(),
        other => panic!("unexpected {other:?}"),
    };
    let nav = scene.nav_dir();
    let old_whpa = nav_index(&scene)
        .whpa
        .expect("initial bake writes WHPA")
        .file;
    fs::write(nav.join("t").join("99_99-0000000000000000.wnav"), b"x").unwrap();
    fs::write(nav.join("t").join("leftover.wnav.part"), b"x").unwrap();
    fs::write(nav.join("islands-0000000000000000.wisl"), b"x").unwrap();
    fs::write(nav.join("hpa-0000000000000000.whpa"), b"x").unwrap();
    fs::write(nav.join("hpa-stale.whpa.part"), b"x").unwrap();
    fs::write(nav.join("notes.txt"), b"keep").unwrap();
    fs::write(scene.walk_dir().join("1_1-0000000000000000.wwlk"), b"x").unwrap();
    fs::write(scene.walk_dir().join("stale.wwlk.part"), b"x").unwrap();
    scene.edit(EAST, |spec| {
        spec.revision = 1;
        spec.height = FLOOR_Z + 3.0;
    });

    let (_, events) = bake_ok(&scene);

    assert!(!nav.join("t").join("99_99-0000000000000000.wnav").exists());
    assert!(!nav.join("t").join("leftover.wnav.part").exists());
    assert!(!nav.join("islands-0000000000000000.wisl").exists());
    assert!(!nav.join("hpa-0000000000000000.whpa").exists());
    assert!(!nav.join("hpa-stale.whpa.part").exists());
    assert!(!scene.walk_dir().join("1_1-0000000000000000.wwlk").exists());
    assert!(!scene.walk_dir().join("stale.wwlk.part").exists());
    assert!(
        nav.join("notes.txt").exists(),
        "a file that is not data stays"
    );
    assert!(
        nav.join(&old_east).exists(),
        "the previous index still names it"
    );
    assert!(
        nav.join(&old_whpa).exists(),
        "the previous index still names the previous WHPA"
    );
    assert!(logged(&events, "navmesh.collect.end"));
    scene.edit(EAST, |spec| {
        spec.revision = 2;
        spec.height = FLOOR_Z + 6.0;
    });

    bake_ok(&scene);

    assert!(
        !nav.join(&old_east).exists(),
        "two generations later it is collected"
    );
    assert!(
        !nav.join(&old_whpa).exists(),
        "two generations later the previous WHPA is collected"
    );
}

#[test]
fn a_map_outside_the_world_layout_gets_nav_files_and_no_walk_folder() {
    let scene = Scene::on_map(UNPLACED_MAP_ID, &ROW);

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.failed), (3, 0));
    assert!(scene.nav_dir().join("index.json").is_file());
    assert!(!scene.walk_dir().exists());
    let skipped = events
        .iter()
        .find(|event| event.event == "navmesh.walk.skipped")
        .expect("the skip is logged");
    assert_eq!(skipped.fields["reason"], "no_world_placement");
}

#[test]
fn an_empty_tile_gets_a_walk_file_whose_wnav_prefix_is_zero() {
    let mut scene = Scene::new(&ROW);
    scene.edit(MIDDLE, |spec| spec.all_holes = true);

    let (outcome, _) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.empty), (2, 1));
    let index = nav_index(&scene);
    assert_eq!(entry_of(&index, MIDDLE).status, AdtStatus::Empty);
    let walk = walk_index(&scene);
    for cell in &walk.cells {
        let file = cell
            .file
            .as_ref()
            .expect("every baked or empty cell has a file");
        let bytes = fs::read(scene.walk_dir().join(&file.name)).unwrap();
        let header = read_wwlk_header(&bytes).expect("a valid header");
        let is_empty_tile = cell.ax == MIDDLE.x;
        assert_eq!(
            header.wnav_sha8 == [0u8; 8],
            is_empty_tile,
            "cell {}",
            cell.ax
        );
    }
}

/// Bakes the row with a water layer on the first tile and reads its report.
///
/// # Returns
///
/// The parsed `report.json`.
fn report_of_a_watery_row() -> Value {
    let mut scene = Scene::new(&ROW);
    scene.edit(WEST, |spec| spec.water_surface = Some(FLOOR_Z + 1.0));
    bake_ok(&scene);
    let text = fs::read(scene.nav_dir().join("report.json")).unwrap();
    serde_json::from_slice(&text).expect("the report is JSON")
}

/// Requires that a JSON object holds every named member.
///
/// # Arguments
///
/// * `value` - The object.
/// * `path` - Where the object sits in the report, for the message.
/// * `names` - The members it must hold.
fn assert_has_keys(value: &Value, path: &str, names: &str) {
    for name in names.split_whitespace() {
        assert!(value.get(name).is_some(), "{path}{name}");
    }
}

#[test]
fn the_report_holds_every_block() {
    let report = report_of_a_watery_row();

    let keys = |value: &Value| -> BTreeSet<String> {
        value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect()
    };
    let set = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    };
    assert_eq!(
        keys(&report),
        set(&[
            "adts", "extremes", "links", "run", "totals", "version", "warnings"
        ])
    );
    assert_has_keys(
        &report["run"],
        "run.",
        "traceId generation startedAt wallMs threads memoryBudgetMiB peakRssBytes settingsHash settingsChanged flags listingMisses cache",
    );
    assert_has_keys(
        &report["totals"],
        "totals.",
        "adts polysByArea wnavBytes wwlkBytes wislBytes islands islandsMs islandsPeakBytes whpaBytes whpaPortals whpaEdges whpaMs surfaceVerticesUnsnapped surfaceSourceMisses waterUnderTerrain",
    );
    let first = &report["adts"][0];
    assert_has_keys(
        first,
        "adts[0].",
        "ax ay status inputHash changedInputs bakeMs gatherMs tileCollisionBytes c1 degenerateDropped bytes walkBytes heightBias steepSamples surfaceVerticesUnsnapped surfaceSourceMisses waterUnderTerrain subtiles error",
    );
    assert_has_keys(
        &report["extremes"],
        "extremes.",
        "capRatio bakeMs bytes verticalSpan heightBiasP95",
    );
    let subtile = &first["subtiles"][0];
    assert_has_keys(
        subtile,
        "subtiles[0].",
        "sc sr polys verts detailTris polysByArea capRatio zMin zMax bytes bakeMs borderEdges borderUnlinked partialContours",
    );
}

/// Builds the report of rows that carry the three source counters.
///
/// # Arguments
///
/// * `counters` - `(surface_vertices_unsnapped, surface_source_misses, water_under_terrain)` of each row.
///
/// # Returns
///
/// The parsed report.
fn report_of_counter_rows(counters: &[(u32, u32, u32)]) -> Value {
    let rows: Vec<AdtRow> = counters
        .iter()
        .enumerate()
        .map(|(slot, (unsnapped, misses, under))| AdtRow {
            ax: u8::try_from(slot).unwrap(),
            ay: 0,
            status: "baked",
            input_hash: None,
            changed_inputs: None,
            error: None,
            report: AdtReport {
                surface_vertices_unsnapped: *unsnapped,
                surface_source_misses: *misses,
                water_under_terrain: *under,
                ..AdtReport::default()
            },
        })
        .collect();
    let info = RunInfo {
        trace_id: "0".repeat(32),
        generation: "0".repeat(32),
        started_at: "2026-01-01T00:00:00.000+00:00".to_owned(),
        wall_ms: 1,
        threads: 1,
        memory_budget_mib: 6144,
        peak_rss_bytes: None,
        settings_hash: 1,
        settings_changed: Vec::new(),
        force: false,
        adts: Vec::new(),
        subtiles_per_adt: 4,
        listing_misses: 0,
        cache: CacheStats::default(),
        islands: IslandsReport::default(),
        whpa: WhpaReport::default(),
        cell_height_yd: 0.2,
        column_margin_yd: 3.0,
    };
    serde_json::from_slice(&report_json(&info, &rows)).expect("the report is JSON")
}

#[test]
fn the_per_tile_counters_add_up_to_the_totals() {
    let report = report_of_counter_rows(&[(1, 2, 3), (10, 20, 30), (100, 200, 300)]);

    assert_eq!(report["totals"]["surfaceVerticesUnsnapped"], 111);
    assert_eq!(report["totals"]["surfaceSourceMisses"], 222);
    assert_eq!(report["totals"]["waterUnderTerrain"], 333);
    let per_adt = &report["adts"][1];
    assert_eq!(per_adt["surfaceVerticesUnsnapped"], 10);
    assert_eq!(per_adt["surfaceSourceMisses"], 20);
    assert_eq!(per_adt["waterUnderTerrain"], 30);
}

#[test]
fn a_water_layer_above_the_floor_bakes_shallow_water() {
    let report = report_of_a_watery_row();

    let shallow = report["totals"]["polysByArea"]["ShallowWater"]
        .as_u64()
        .unwrap();
    assert!(
        shallow > 0,
        "the water layer over the first chunk bakes shallow water"
    );
}

#[test]
fn the_manifest_round_trips_and_garbage_never_parses_into_a_manifest() {
    let scene = Scene::new(&ROW);
    let ctx = scene.ctx();
    let selected: Vec<AdtCoord> = scene.tiles.keys().copied().collect();
    let plan = plan_adts(&ctx, &selected, None, None).expect("the plan builds");
    let manifest: &Manifest = &plan[0].manifest;

    let bytes = manifest_json(manifest);
    let parsed = parse_manifest(&bytes).expect("a manifest parses");

    assert_eq!(&parsed, manifest);
    assert_eq!(manifest_json(&parsed), bytes);
    // The last byte is the newline, which a parser may do without.
    for cut in 0..bytes.len() - 1 {
        assert!(
            parse_manifest(&bytes[..cut]).is_err(),
            "prefix of {cut} bytes"
        );
    }
    let mut seed = 0x2545_f491_u32;
    for length in 0..96_usize {
        let mut noise = Vec::with_capacity(length);
        for _ in 0..length {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            noise.push(seed.to_le_bytes()[2]);
        }
        assert!(parse_manifest(&noise).is_err());
    }
}

#[test]
fn the_thread_count_follows_cpus_request_and_memory() {
    assert_eq!(bake_threads(24, None, 6144, 512), 10);
    assert_eq!(bake_threads(24, Some(4), 6144, 512), 4);
    assert_eq!(bake_threads(24, Some(100), 6144, 512), 10);
    assert_eq!(bake_threads(2, None, 65_536, 512), 2);
    assert_eq!(bake_threads(24, None, 1536, 512), 1);
    assert_eq!(bake_threads(24, None, 2048, 512), 2);
    assert_eq!(bake_threads(24, None, 1535, 512), 1);
    assert_eq!(bake_threads(24, None, 100, 512), 1);
    assert_eq!(bake_threads(1, Some(0), 6144, 512), 1);
}

/// A map outcome with a number of failed ADTs.
///
/// # Arguments
///
/// * `map_id` - The map.
/// * `failed` - Failed ADTs.
///
/// # Returns
///
/// The outcome.
fn outcome_with(map_id: u32, failed: u32) -> MapOutcome {
    MapOutcome {
        map_id,
        generation: Some("00".repeat(16)),
        baked: 1,
        skipped: 0,
        empty: 0,
        failed,
        pending: 0,
    }
}

#[test]
fn the_worst_exit_code_of_several_maps_wins_one_over_three_over_zero() {
    let code = |results: Vec<Result<MapOutcome, CliError>>| match combine(results) {
        Ok(_) => 0,
        Err(error) => crate::exit_code(&error),
    };
    let lock = || Err(CliError::Navmesh("held".to_owned()));

    assert_eq!(
        code(vec![Ok(outcome_with(0, 0)), Ok(outcome_with(1, 0))]),
        0
    );
    assert_eq!(
        code(vec![Ok(outcome_with(0, 0)), Ok(outcome_with(1, 2))]),
        3
    );
    assert_eq!(code(vec![Ok(outcome_with(0, 2)), lock()]), 1);
    assert_eq!(code(vec![lock(), Ok(outcome_with(0, 2))]), 1);
    assert_eq!(code(vec![Ok(outcome_with(0, 0)), lock()]), 1);
    let CliError::NavmeshAdtFailures { failed } =
        combine(vec![Ok(outcome_with(0, 2)), Ok(outcome_with(1, 3))]).unwrap_err()
    else {
        panic!("expected the failure count");
    };
    assert_eq!(failed, 5);
}

#[test]
fn every_usage_problem_is_listed_at_once() {
    let wdt = [AdtCoord { x: 32, y: 32 }];
    let bad = args_for(Some(0), false, &["1_2", "xx", "99_01", "32_32", "40_40"], 5);

    let problems = usage_problems(&bad, Some(&wdt), 2);

    let text = problems.join("\n");
    assert_eq!(problems.len(), 6, "{text}");
    for needle in [
        "--subtiles-per-adt",
        "1_2",
        "xx",
        "99_01",
        "40_40",
        "curated",
    ] {
        assert!(text.contains(needle), "{needle} in {text}");
    }
    let ok = args_for(Some(0), false, &["32_32"], 8);
    assert!(usage_problems(&ok, Some(&wdt), 0).is_empty());
    let (parsed, bad_tokens) = parse_adt_tokens(&["33_02".to_owned(), "33_02".to_owned()]);
    assert_eq!((parsed.len(), bad_tokens.len()), (1, 0));
}

/// Settings for a `run` that fails before the install is opened.
///
/// # Arguments
///
/// * `dir` - A scratch folder.
/// * `curated` - The curated file.
///
/// # Returns
///
/// The settings.
fn settings_for(dir: &std::path::Path, curated: Option<PathBuf>) -> Settings {
    Settings {
        wow_root: dir.join("no-install"),
        wow_product: "wowf".to_owned(),
        tiles_dir: dir.to_path_buf(),
        cache_dir: dir.join("cache"),
        npcs3d_dir: None,
        database_url: None,
        collision_model_cache_mib: 512,
        route_curated_file: curated,
        nav_bake_memory_mb: 6144,
        nav_bake_threads: None,
    }
}

/// Builds the arguments of `navmesh`.
///
/// # Arguments
///
/// * `map_id` - `--map-id`.
/// * `all` - `--all`.
/// * `adts` - `--adts`.
/// * `k` - `--subtiles-per-adt`.
///
/// # Returns
///
/// The arguments.
fn args_for(map_id: Option<u32>, all: bool, adts: &[&str], k: u8) -> NavmeshArgs {
    NavmeshArgs {
        scope: MapScope {
            map_id,
            all,
            no_db: false,
            log_file: None,
        },
        adts: adts.iter().map(|token| (*token).to_owned()).collect(),
        force: false,
        subtiles_per_adt: k,
        threads: None,
        dry_run: false,
        break_lock: false,
        explain: None,
        debug_dump: None,
    }
}

#[test]
fn run_reports_every_usage_problem_before_it_opens_the_install() {
    let dir = super::testkit::TempDir::new();
    let curated = dir.path().join("transports.json");
    fs::write(&curated, b"{}").unwrap();
    let settings = settings_for(dir.path(), Some(curated));

    let error = super::run(&settings, &args_for(Some(0), false, &["xx", "5_5"], 5)).unwrap_err();

    let CliError::Usage(text) = &error else {
        panic!("expected a usage error, got {error:?}");
    };
    for needle in ["--subtiles-per-adt", "xx", "5_5", "curated"] {
        assert!(text.contains(needle), "{needle} in {text}");
    }
    assert_eq!(crate::exit_code(&error), 2);
    assert!(!dir.path().join("nav").exists());
}

#[test]
fn run_needs_a_map_selection_and_the_curated_file_path() {
    let dir = super::testkit::TempDir::new();
    let settings = settings_for(dir.path(), None);

    let neither = super::run(&settings, &args_for(None, false, &[], 4)).unwrap_err();
    let both = super::run(&settings, &args_for(Some(0), true, &[], 4)).unwrap_err();
    let missing = super::run(&settings, &args_for(Some(0), false, &[], 4)).unwrap_err();

    assert!(matches!(neither, CliError::Usage(_)));
    assert!(matches!(both, CliError::Usage(_)));
    assert!(matches!(
        missing,
        CliError::MissingEnv("ROUTE_CURATED_FILE")
    ));
    assert_eq!(crate::exit_code(&missing), 2);
}

#[test]
fn the_stage_reads_each_distinct_model_in_the_pool_before_it_builds_the_index() {
    let tiles: Vec<ObjectTile> = ROW
        .iter()
        .map(|tile| ObjectTile {
            tile: *tile,
            root: root_key(*tile, 0),
            obj0: Some(obj0_key(*tile, 0)),
            wmo: Vec::new(),
            m2: [5001_u32, 5002, 5001]
                .iter()
                .enumerate()
                .map(|(slot, id)| MddfEntry {
                    file_data_id: Some(*id),
                    name_path: None,
                    unique_id: u32::from(tile.x) * 100 + u32::try_from(slot).unwrap(),
                    position: [0.0, 0.0, 0.0],
                    rotation_deg: [0.0; 3],
                    scale: 1.0,
                    raw_scale: 1024,
                    flags: 0,
                })
                .collect(),
        })
        .collect();
    let inputs = TestInputs::default();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .thread_name(|index| format!("navmesh-bake-{index}"))
        .build()
        .unwrap();

    build_map_index(&pool, &inputs, tiles, MAP_ID).expect("the index builds");

    let calls = inputs.calls();
    let from_pool = |call: &super::testkit::ModelCall| call.thread.starts_with("navmesh-bake-");
    let first_outside = calls
        .iter()
        .position(|call| !from_pool(call))
        .expect("the index build asks for the models itself");
    let pool_models: BTreeSet<String> = calls
        .iter()
        .filter(|call| from_pool(call))
        .map(|call| format!("{:?}", call.model))
        .collect();
    let wanted: BTreeSet<String> = [5001_u32, 5002]
        .iter()
        .map(|id| format!("{:?}", ModelRef::FileDataId(*id)))
        .collect();
    assert_eq!(
        pool_models, wanted,
        "every distinct model is read in the pool"
    );
    assert!(
        calls[..first_outside].iter().all(from_pool),
        "the pool reads come before the first read of the index build"
    );
    assert!(calls[first_outside..].iter().all(|call| !from_pool(call)));
}

#[test]
fn the_decision_names_the_reason_of_each_case() {
    use super::plan::{Reason, decide};
    let hash = [7u8; 16];
    let baked = |input: [u8; 16]| AdtEntry {
        ax: 1,
        ay: 1,
        input_hash: Some(input),
        status: AdtStatus::Empty,
    };
    let failed = AdtEntry {
        ax: 1,
        ay: 1,
        input_hash: None,
        status: AdtStatus::Failed(navmesh::index::AdtFailure {
            kind: FailureKind::Input,
            sc: None,
            sr: None,
            detail: String::new(),
        }),
    };
    let pending = AdtEntry {
        ax: 1,
        ay: 1,
        input_hash: None,
        status: AdtStatus::Pending,
    };

    assert_eq!(decide(None, None, 5, hash, false, true), Reason::New);
    assert_eq!(
        decide(Some(&pending), Some(5), 5, hash, false, true),
        Reason::New
    );
    assert_eq!(
        decide(Some(&failed), Some(5), 5, hash, false, true),
        Reason::FailedBefore
    );
    assert_eq!(
        decide(Some(&baked(hash)), Some(4), 5, hash, false, true),
        Reason::SettingsChanged
    );
    assert_eq!(
        decide(Some(&baked([8; 16])), Some(5), 5, hash, false, true),
        Reason::InputChanged
    );
    assert_eq!(
        decide(Some(&baked(hash)), Some(5), 5, hash, false, false),
        Reason::FileMissing
    );
    assert_eq!(
        decide(Some(&baked(hash)), Some(5), 5, hash, true, true),
        Reason::Forced
    );
    assert_eq!(
        decide(Some(&baked(hash)), Some(5), 5, hash, false, true),
        Reason::Unchanged
    );
    assert!(!Reason::Unchanged.bakes());
    assert!(Reason::FileMissing.bakes());
}

#[test]
fn a_changed_setting_rebakes_every_tile_and_the_report_names_the_field() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    scene.nav.max_edge_len_cells = 40;

    let (outcome, _) = bake_ok(&scene);

    assert_eq!(outcome.baked, 3);
    let text = fs::read(scene.nav_dir().join("report.json")).unwrap();
    let report: Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(
        report["run"]["settingsChanged"],
        serde_json::json!(["maxEdgeLenCells"])
    );
}

#[test]
fn a_tile_whose_file_vanished_is_baked_again_and_a_failed_tile_is_retried() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let index = nav_index(&scene);
    let AdtStatus::Baked(baked) = &entry_of(&index, MIDDLE).status else {
        panic!("the middle tile is baked");
    };
    fs::remove_file(scene.nav_dir().join(&baked.file)).unwrap();

    let (_, events) = bake_ok(&scene);

    let expected: BTreeSet<(u8, u8)> = [pair(MIDDLE)].into();
    assert_eq!(rebaked(&events), expected);
    scene.edit(EAST, |spec| {
        spec.revision = 1;
        spec.unreadable = true;
    });
    let (failed_run, _) = bake_ok(&scene);
    assert!(failed_run.failed >= 1);
    scene.edit(EAST, |spec| spec.unreadable = false);

    let (_, retry) = bake_ok(&scene);

    assert!(rebaked(&retry).contains(&pair(EAST)));
    assert_no_failures(&scene);
}

#[test]
fn the_index_is_written_last_so_a_run_that_stops_earlier_leaves_the_previous_index() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let before = fs::read(scene.nav_dir().join("index.json")).unwrap();
    // A file where the manifests folder belongs makes the manifest writes fail after the data files exist.
    fs::remove_dir_all(scene.nav_dir().join("inputs")).unwrap();
    fs::write(scene.nav_dir().join("inputs"), b"not a folder").unwrap();
    scene.edit(EAST, |spec| spec.revision = 1);

    let (result, events) = run_scene(&scene);

    let error = result.unwrap_err();
    assert!(matches!(error, CliError::Io { .. }), "{error:?}");
    assert_eq!(
        fs::read(scene.nav_dir().join("index.json")).unwrap(),
        before
    );
    assert!(!scene.nav_dir().join("index.prev.json").exists());
    assert!(!logged(&events, "navmesh.index.published"));
    assert!(!scene.nav_dir().join(".lock").exists());
    let index = nav_index(&scene);
    let AdtStatus::Baked(baked) = &entry_of(&index, EAST).status else {
        panic!("the east tile is still baked in the previous index");
    };
    assert!(scene.nav_dir().join(&baked.file).is_file());
    assert!(
        tile_files(&scene).len() > 3,
        "the new data files were written before the failure"
    );
}

#[test]
fn the_navmesh_command_lists_every_flag_including_explain_and_debug_dump() {
    use clap::CommandFactory;

    let mut command = crate::cli::Cli::command();
    let navmesh = command
        .find_subcommand_mut("navmesh")
        .expect("the navmesh subcommand exists");

    let longs: BTreeSet<String> = navmesh
        .get_arguments()
        .filter_map(|arg| arg.get_long().map(str::to_owned))
        .collect();

    for flag in [
        "map-id",
        "all",
        "adts",
        "force",
        "subtiles-per-adt",
        "threads",
        "dry-run",
        "break-lock",
        "explain",
        "debug-dump",
    ] {
        assert!(longs.contains(flag), "--{flag} is listed");
    }

    let help = navmesh.render_help().to_string();
    assert!(
        help.contains("--explain <AX_AY>"),
        "help output lists --explain <AX_AY>, got:\n{help}"
    );
    assert!(
        help.contains("--debug-dump <DIR>"),
        "help output lists --debug-dump <DIR>, got:\n{help}"
    );
}

#[test]
fn a_failed_tile_outside_adts_stays_failed_and_the_run_still_exits_three() {
    let mut scene = Scene::new(&ROW);
    scene.edit(EAST, |spec| spec.unreadable = true);
    let (first, _) = bake_ok(&scene);
    let failed_before = first.failed;
    assert!(failed_before >= 1);
    scene.flags.adts = vec![WEST];

    let (outcome, _) = bake_ok(&scene);

    assert_eq!(outcome.failed, failed_before);
    assert_eq!(outcome.pending, 0);
    let index = nav_index(&scene);
    assert!(matches!(
        entry_of(&index, EAST).status,
        AdtStatus::Failed(_)
    ));
    let error = combine(vec![Ok(outcome)]).unwrap_err();
    assert_eq!(crate::exit_code(&error), 3);
}

#[test]
fn a_walk_index_left_behind_by_a_failed_walk_write_is_rebuilt_on_the_next_run() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let old_walk = fs::read(scene.walk_dir().join("index.json")).unwrap();
    scene.edit(EAST, |spec| spec.revision = 1);
    bake_ok(&scene);
    // The walk index write of the second run is lost: the old walk index stays next to the new nav index.
    fs::write(scene.walk_dir().join("index.json"), &old_walk).unwrap();

    let (outcome, events) = bake_ok(&scene);

    assert_eq!(outcome.baked, 3);
    assert_eq!(rebaked(&events).len(), 3);
    assert_eq!(
        walk_index(&scene).nav_generation,
        nav_index(&scene).generation
    );
}

#[test]
fn a_skipped_tile_keeps_its_walk_file_and_its_bytes() {
    let mut scene = Scene::new(&ROW);
    bake_ok(&scene);
    let cell_file = |scene: &Scene| {
        let walk = walk_index(scene);
        let cell = walk.cells.iter().find(|cell| cell.ax == WEST.x).unwrap();
        cell.file.clone().expect("the west cell has a file")
    };
    let before = cell_file(&scene);
    let bytes_before = fs::read(scene.walk_dir().join(&before.name)).unwrap();
    scene.edit(EAST, |spec| spec.revision = 1);

    let (outcome, events) = bake_ok(&scene);

    assert!(!rebaked(&events).contains(&pair(WEST)));
    assert_eq!(outcome.skipped, 1);
    let after = cell_file(&scene);
    assert_eq!(after.name, before.name);
    assert_eq!(
        fs::read(scene.walk_dir().join(&after.name)).unwrap(),
        bytes_before
    );
}

#[test]
fn a_world_cell_outside_u16_fails_that_tile_with_kind_input_and_the_others_publish() {
    let mut scene = Scene::new(&ROW);
    let mut placement = placement_of(MAP_ID, LAYOUT).expect("the map is in the layout");
    // The west tile lands on world column -1; the others stay inside the grid.
    placement.world_x = -i32::from(WEST.x) - 1;
    scene.placement_override = Some(placement);

    let (outcome, events) = bake_ok(&scene);

    assert_eq!((outcome.baked, outcome.failed), (2, 1));
    let index = nav_index(&scene);
    let AdtStatus::Failed(failure) = &entry_of(&index, WEST).status else {
        panic!("the west tile should have failed");
    };
    assert_eq!(failure.kind, FailureKind::Input);
    assert!(matches!(
        entry_of(&index, MIDDLE).status,
        AdtStatus::Baked(_)
    ));
    assert!(matches!(entry_of(&index, EAST).status, AdtStatus::Baked(_)));
    let failed = events
        .iter()
        .find(|event| event.event == "navmesh.adt.failed")
        .expect("the failure is logged");
    assert_eq!(failed.fields["kind"], "input");
}

#[test]
fn an_error_after_the_publish_is_logged_and_the_exit_code_stays() {
    let scene = Scene::new(&ROW);
    // A folder where the report file belongs makes the last write of the run fail.
    fs::create_dir_all(scene.nav_dir().join("report.json")).unwrap();

    let (result, events) = run_scene(&scene);

    let outcome = result.expect("a post-publish error does not fail the run");
    assert_eq!((outcome.baked, outcome.failed), (3, 0));
    assert!(logged(&events, "navmesh.post_publish_error"));
    let ended = events
        .iter()
        .find(|event| event.event == "navmesh.run.end")
        .expect("the run end is logged");
    assert_eq!(ended.fields["exit_code"], "0");
    assert!(scene.nav_dir().join("index.json").is_file());
    assert_eq!(nav_index(&scene).adts.len(), 3);
}

#[test]
fn matched_border_edges_without_a_link_fail_the_sub_tile_with_kind_border_unlinked() {
    let own = SubtileKey {
        adt: AdtKey { ax: 33, ay: 32 },
        sc: 2,
        sr: 1,
    };

    let linked = unlinked_verdict(
        own,
        BorderReport {
            matched_edges: 4,
            unlinked_edges: 0,
        },
    );
    let unlinked = unlinked_verdict(
        own,
        BorderReport {
            matched_edges: 4,
            unlinked_edges: 3,
        },
    );

    assert!(linked.is_none());
    let (event, failure) = unlinked.expect("unlinked edges are a finding");
    assert_eq!(
        event,
        VerifyEvent::BorderUnlinked {
            sc: 2,
            sr: 1,
            edges: 3
        }
    );
    assert_eq!(failure.kind, FailureKind::BorderUnlinked);
    assert_eq!((failure.sc, failure.sr), (Some(2), Some(1)));
    let outcome = VerifyOutcome {
        adt: own.adt,
        failure: Some(failure),
        events: vec![event],
        borders: std::collections::BTreeMap::new(),
        link_ends: Vec::new(),
    };
    let ((), events) = Capture::run(|| log_verify(MAP_ID, &outcome));
    let logged_event = events
        .iter()
        .find(|seen| seen.event == "navmesh.border.unlinked")
        .expect("the finding is logged");
    assert_eq!(logged_event.fields["edges"], "3");
}

#[test]
fn a_neighbour_file_that_cannot_be_read_back_fails_the_tile_with_kind_reread() {
    let scene = Scene::new(&ROW);
    bake_ok(&scene);
    let index = nav_index(&scene);
    let current = current_of(&index.adts);
    let middle = AdtKey {
        ax: MIDDLE.x,
        ay: MIDDLE.y,
    };
    let healthy = verify_adt(&scene.ctx(), middle, &current);
    assert!(healthy.failure.is_none(), "{:?}", healthy.failure);
    let AdtStatus::Baked(west) = &entry_of(&index, WEST).status else {
        panic!("the west tile is baked");
    };
    let west_path = scene.nav_dir().join(&west.file);
    fs::write(&west_path, b"not a wnav file").unwrap();

    let garbage = verify_adt(&scene.ctx(), middle, &current);

    let failure = garbage.failure.expect("garbage cannot be read back");
    assert_eq!(failure.kind, FailureKind::Reread);
    fs::remove_file(&west_path).unwrap();

    let missing = verify_adt(&scene.ctx(), middle, &current);

    let failure = missing.failure.expect("a missing file cannot be read back");
    assert_eq!(failure.kind, FailureKind::Reread);
    assert!(failure.detail.contains("could not be read back"));
}

#[test]
fn the_height_bias_is_seeded_and_the_steep_samples_lie_in_the_steep_band() {
    let build = || {
        let mut scene = Scene::new(&ROW);
        scene.nav.steep_from_deg = 46.0;
        // The climb must cover the steep band.
        scene.nav.climb_cells = 16;
        scene.edit(MIDDLE, |spec| spec.ramp_deg = Some(48.0));
        scene.edit(EAST, |spec| spec.all_holes = true);
        bake_ok(&scene);
        let text = fs::read(scene.nav_dir().join("report.json")).unwrap();
        let report: Value = serde_json::from_slice(&text).unwrap();
        report
    };
    let first = build();
    let second = build();

    let adt_of = |report: &Value, tile: AdtCoord| -> Value {
        report["adts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|adt| adt["ax"] == tile.x)
            .unwrap()
            .clone()
    };
    for tile in [WEST, MIDDLE] {
        let bias = &adt_of(&first, tile)["heightBias"];
        for name in ["mean", "p95", "max"] {
            let value = bias[name].as_f64().expect("a number");
            assert!((0.0..=4.0).contains(&value), "{name} {value}");
        }
        assert_eq!(bias, &adt_of(&second, tile)["heightBias"], "seeded");
    }
    assert!(adt_of(&first, EAST)["heightBias"].is_null());
    assert_eq!(adt_of(&first, WEST)["steepSamples"], serde_json::json!([]));
    let steep = adt_of(&first, MIDDLE)["steepSamples"].clone();
    let samples = steep.as_array().unwrap();
    assert!(!samples.is_empty() && samples.len() <= 5, "{samples:?}");
    for sample in samples {
        let slope = sample["slopeDeg"].as_f64().unwrap();
        assert!(slope > 46.0 && slope <= 50.0, "{slope}");
    }
    assert_eq!(steep, adt_of(&second, MIDDLE)["steepSamples"]);
}

/// Collects every leaf of a JSON value with the member it hangs from.
///
/// # Arguments
///
/// * `value` - The value.
/// * `member` - The name of the member that holds it, empty for the root.
/// * `leaves` - Receives `(member, leaf)`.
fn collect_leaves(value: &Value, member: &str, leaves: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) => {
            for (name, inner) in map {
                collect_leaves(inner, name, leaves);
            }
        }
        Value::Array(items) => {
            for inner in items {
                collect_leaves(inner, member, leaves);
            }
        }
        leaf => leaves.push((member.to_owned(), leaf.clone())),
    }
}

#[test]
fn every_leaf_of_the_report_is_a_number_a_flag_or_an_allowed_identifier() {
    let report = report_of_a_watery_row();

    let mut leaves = Vec::new();
    collect_leaves(&report, "", &mut leaves);

    assert!(report["warnings"].is_array());
    let texts = [
        "traceId",
        "generation",
        "startedAt",
        "status",
        "inputHash",
        "settingsHash",
        "kind",
        "detail",
        "area",
        "end",
    ];
    for (member, leaf) in &leaves {
        match leaf {
            Value::Number(_) | Value::Bool(_) | Value::Null => {}
            Value::String(text) => {
                assert!(texts.contains(&member.as_str()), "{member}: {text}");
                let is_plain = !text.contains('/') && !text.contains('\\');
                assert!(is_plain, "{member} looks like a path: {text}");
            }
            other => panic!("{member}: {other:?}"),
        }
    }
    assert!(leaves.len() > 100, "the walk reached the leaves");
}

#[test]
fn a_run_logs_its_start_summary_and_end_events_with_their_fields() {
    let scene = Scene::new(&ROW);

    let (_, events) = bake_ok(&scene);

    let event = |name: &str| -> &Captured {
        events
            .iter()
            .find(|event| event.event == name)
            .unwrap_or_else(|| panic!("{name} is logged"))
    };
    let has_fields = |name: &str, fields: &[&str]| {
        let seen = event(name);
        for field in fields {
            assert!(seen.fields.contains_key(*field), "{name}.{field}");
        }
    };
    has_fields(
        "navmesh.run.start",
        &[
            "map_id",
            "adts_selected",
            "threads",
            "settings_hash",
            "force",
            "subtiles_per_adt",
        ],
    );
    assert_eq!(event("navmesh.run.start").fields["adts_selected"], "3");
    assert_eq!(event("navmesh.run.start").fields["subtiles_per_adt"], "4");
    has_fields(
        "navmesh.verify.end",
        &["map_id", "checked", "failed", "duration_ms"],
    );
    assert_eq!(event("navmesh.verify.end").fields["checked"], "3");
    has_fields(
        "navmesh.islands.end",
        &["map_id", "islands", "peak_bytes", "duration_ms"],
    );
    has_fields(
        "navmesh.index.published",
        &[
            "map_id",
            "generation",
            "baked",
            "empty",
            "failed",
            "pending",
        ],
    );
    assert_eq!(
        event("navmesh.index.published").fields["generation"],
        nav_index(&scene).generation.to_hex()
    );
    has_fields("navmesh.run.end", &["map_id", "duration_ms", "exit_code"]);
    assert_eq!(event("navmesh.run.end").fields["exit_code"], "0");
    let order: Vec<&str> = events
        .iter()
        .map(|event| event.event.as_str())
        .filter(|name| name.starts_with("navmesh.run.") || *name == "navmesh.index.published")
        .collect();
    assert_eq!(
        order,
        [
            "navmesh.run.start",
            "navmesh.index.published",
            "navmesh.run.end"
        ]
    );
}

/// Recursively snapshots every relative file path and its exact bytes under `root`.
///
/// # Arguments
///
/// * `root` - The directory to walk; a missing directory gives an empty map.
///
/// # Returns
///
/// Sorted map from relative path string to file bytes.
fn snapshot_dir(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .expect("under base")
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = fs::read(&path).expect("file is readable");
                out.insert(rel, bytes);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Parses an OBJ file, validates that every face index is 1-based and within the vertex count, and returns the
/// vertex count, face count and ordered group names.
///
/// # Arguments
///
/// * `text` - The Wavefront OBJ text.
///
/// # Returns
///
/// `(vertex_count, face_count, groups)` in appearance order.
fn validate_obj(text: &str) -> (u32, usize, Vec<String>) {
    let mut vertices: u32 = 0;
    let mut faces: usize = 0;
    let mut groups = Vec::new();
    let mut face_indices: Vec<Vec<u32>> = Vec::new();
    for line in text.lines() {
        if line.starts_with("v ") {
            let coords: Vec<&str> = line.split_whitespace().skip(1).collect();
            assert_eq!(coords.len(), 3, "vertex line: {line}");
            vertices += 1;
        } else if let Some(name) = line.strip_prefix("g ") {
            groups.push(name.to_owned());
        } else if line.starts_with("f ") {
            let indices: Vec<u32> = line
                .split_whitespace()
                .skip(1)
                .map(|tok| tok.parse::<u32>().expect("u32 face index"))
                .collect();
            assert!(indices.len() >= 3, "face line: {line}");
            face_indices.push(indices);
            faces += 1;
        }
    }
    for face in &face_indices {
        for &idx in face {
            assert!(
                idx >= 1 && idx <= vertices,
                "index {idx} out of 1..={vertices}"
            );
        }
    }
    (vertices, faces, groups)
}

#[test]
fn explain_without_previous_bake_prints_manifest_and_writes_nothing() {
    let mut scene = Scene::new(&ROW);
    // Mark WEST unreadable to prove --explain never gathers geometry.
    scene.edit(WEST, |spec| spec.unreadable = true);
    scene.flags.explain = Some(WEST);
    let before = snapshot_dir(scene.nav_dir().parent().unwrap().parent().unwrap());

    let (outcome, events) = bake_ok(&scene);

    assert_eq!(outcome.generation, None);
    let after = snapshot_dir(scene.nav_dir().parent().unwrap().parent().unwrap());
    assert_eq!(before, after, "--explain must write nothing");
    assert!(
        !scene.nav_dir().join(".lock").exists(),
        "--explain must take no lock"
    );

    let raw = scene.dry_run_bytes.lock().unwrap().clone();
    assert!(raw.ends_with(b"\n"));
    let doc: Value = serde_json::from_slice(&raw).expect("valid JSON");
    assert_eq!(doc["mapId"], MAP_ID);
    assert_eq!(doc["ax"], WEST.x);
    assert_eq!(doc["ay"], WEST.y);
    assert_eq!(doc["status"], "absent");
    assert_eq!(doc["diff"]["previous"], false);
    assert_eq!(doc["diff"]["settingsChanged"], false);
    assert_eq!(doc["diff"]["inputHashChanged"], false);
    assert_eq!(doc["diff"]["added"], serde_json::json!([]));
    assert_eq!(doc["diff"]["removed"], serde_json::json!([]));
    assert_eq!(doc["diff"]["changed"], serde_json::json!([]));
    assert_eq!(doc["diff"]["linksAdded"], serde_json::json!([]));
    assert_eq!(doc["diff"]["linksRemoved"], serde_json::json!([]));

    let explain_event = events
        .iter()
        .find(|ev| ev.event == "navmesh.explain.end")
        .expect("navmesh.explain.end is logged");
    assert_eq!(explain_event.fields["map_id"], MAP_ID.to_string());
    assert_eq!(explain_event.fields["ax"], WEST.x.to_string());
    assert_eq!(explain_event.fields["ay"], WEST.y.to_string());
    assert_eq!(explain_event.fields["input_hash_changed"], "false");

    // Now make WEST readable, bake it, and verify the stored inputHash equals what --explain printed.
    let explained_hash = doc["inputHash"].as_str().unwrap().to_owned();
    scene.edit(WEST, |spec| spec.unreadable = false);
    scene.flags.explain = None;
    bake_ok(&scene);
    let stored = entry_of(&nav_index(&scene), WEST)
        .input_hash
        .expect("baked entry has inputHash");
    assert_eq!(explained_hash, navmesh::hex(&stored));
}

#[test]
fn explain_after_bake_reports_changed_key_moved_link_unchanged_and_malformed_manifest() {
    let mut scene = Scene::new(&ROW);
    let original_link = link_in(7, WEST, FLOOR_Z, FLOOR_Z);
    scene.links.push(original_link.clone());
    bake_ok(&scene);

    // Unchanged ADT: previous=true, empty diff lists, inputHashChanged=false, writes nothing.
    scene.flags.explain = Some(WEST);
    let tiles_root = scene
        .nav_dir()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let before_unchanged = snapshot_dir(&tiles_root);
    let (_, unchanged_events) = bake_ok(&scene);
    let after_unchanged = snapshot_dir(&tiles_root);
    assert_eq!(before_unchanged, after_unchanged);

    let unchanged: Value =
        serde_json::from_slice(&scene.dry_run_bytes.lock().unwrap()).expect("valid JSON");
    assert_eq!(unchanged["status"], "baked");
    assert_eq!(unchanged["diff"]["previous"], true);
    assert_eq!(unchanged["diff"]["settingsChanged"], false);
    assert_eq!(unchanged["diff"]["inputHashChanged"], false);
    assert_eq!(unchanged["diff"]["added"], serde_json::json!([]));
    assert_eq!(unchanged["diff"]["removed"], serde_json::json!([]));
    assert_eq!(unchanged["diff"]["changed"], serde_json::json!([]));
    assert_eq!(unchanged["diff"]["linksAdded"], serde_json::json!([]));
    assert_eq!(unchanged["diff"]["linksRemoved"], serde_json::json!([]));
    let ev_unchanged = unchanged_events
        .iter()
        .find(|ev| ev.event == "navmesh.explain.end")
        .unwrap();
    assert_eq!(ev_unchanged.fields["input_hash_changed"], "false");

    // Change one content key (WEST root file) and move link 7 (new geometry hash).
    let old_root = root_key(WEST, 0);
    let new_root_key = [0xAB; 16];
    scene.replace_root_content_key(WEST, new_root_key);
    let old_link_hash = original_link.geometry_hash.clone();
    let new_link_hash = "fedcba9876543210".to_owned();
    scene.links[0].geometry_hash.clone_from(&new_link_hash);

    scene.dry_run_bytes.lock().unwrap().clear();
    let before_changed = snapshot_dir(&tiles_root);
    let (_, changed_events) = bake_ok(&scene);
    let after_changed = snapshot_dir(&tiles_root);
    assert_eq!(before_changed, after_changed);

    let changed: Value =
        serde_json::from_slice(&scene.dry_run_bytes.lock().unwrap()).expect("valid JSON");
    assert_eq!(changed["diff"]["previous"], true);
    assert_eq!(changed["diff"]["inputHashChanged"], true);
    assert_eq!(changed["diff"]["added"], serde_json::json!([]));
    assert_eq!(changed["diff"]["removed"], serde_json::json!([]));
    assert_eq!(
        changed["diff"]["changed"],
        serde_json::json!([[
            old_root.file_id,
            navmesh::hex(&old_root.content_key),
            navmesh::hex(&new_root_key),
        ]])
    );
    assert_eq!(
        changed["diff"]["linksAdded"],
        serde_json::json!([[7, new_link_hash]])
    );
    assert_eq!(
        changed["diff"]["linksRemoved"],
        serde_json::json!([[7, old_link_hash]])
    );
    let ev_changed = changed_events
        .iter()
        .find(|ev| ev.event == "navmesh.explain.end")
        .unwrap();
    assert_eq!(ev_changed.fields["input_hash_changed"], "true");

    // ADT not in WDT -> Usage error (exit 2).
    scene.flags.explain = Some(AdtCoord { x: 10, y: 10 });
    let (missing_res, _) = run_scene(&scene);
    let missing_err = missing_res.unwrap_err();
    assert!(matches!(missing_err, CliError::Usage(_)), "{missing_err:?}");
    assert_eq!(crate::exit_code(&missing_err), 2);

    // Malformed previous manifest -> Navmesh error (exit 1).
    scene.flags.explain = Some(WEST);
    let manifest_file = scene
        .nav_dir()
        .join("inputs")
        .join(format!("{:02}_{:02}.json", WEST.x, WEST.y));
    fs::write(&manifest_file, b"{not valid json").unwrap();
    let (malformed_res, _) = run_scene(&scene);
    let malformed_err = malformed_res.unwrap_err();
    assert!(
        matches!(malformed_err, CliError::Navmesh(_)),
        "{malformed_err:?}"
    );
    assert_eq!(crate::exit_code(&malformed_err), 1);
}

#[test]
fn usage_aggregates_explain_with_all_dry_run_with_debug_dump_and_malformed_explain() {
    let dir = super::testkit::TempDir::new();
    let curated = dir.path().join("transports.json");
    fs::write(&curated, b"{}").unwrap();
    let settings = settings_for(dir.path(), Some(curated));

    let mut args = args_for(None, true, &[], 4);
    args.explain = Some("bad_adt".to_owned());
    args.dry_run = true;
    args.debug_dump = Some(dir.path().join("dump"));

    let error = super::run(&settings, &args).unwrap_err();
    let CliError::Usage(text) = &error else {
        panic!("expected Usage, got {error:?}");
    };
    for needle in [
        "--explain cannot be combined with --all",
        "--dry-run cannot be combined with --debug-dump",
        "bad_adt",
        "curated",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in {text}");
    }
    assert_eq!(crate::exit_code(&error), 2);

    // --explain without --map-id or --all also reports Usage.
    let mut no_map = args_for(None, false, &[], 4);
    no_map.explain = Some("32_32".to_owned());
    let problems = usage_problems(&no_map, Some(&[WEST]), 0);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("--explain requires --map-id")),
        "{problems:?}"
    );

    // --explain ADT outside WDT joins usage_problems.
    let mut outside = args_for(Some(0), false, &[], 4);
    outside.explain = Some("10_10".to_owned());
    let outside_problems = usage_problems(&outside, Some(&[WEST]), 0);
    assert!(
        outside_problems
            .iter()
            .any(|p| p.contains("--explain entry 10_10 is not in the WDT")),
        "{outside_problems:?}"
    );

    // Negative / boundary cases for parse_adt_token.
    for bad in [
        "", "32", "3_32", "32_3", "64_00", "00_64", "99_99", "32_32_00", "-1_00", "aa_bb",
    ] {
        assert_eq!(parse_adt_token(bad), None, "token {bad:?} must fail");
    }
    assert_eq!(parse_adt_token("00_00"), Some(AdtCoord { x: 0, y: 0 }));
    assert_eq!(parse_adt_token("63_63"), Some(AdtCoord { x: 63, y: 63 }));
}

#[test]
fn debug_dump_writes_three_obj_files_per_subtile_and_does_not_alter_published_output() {
    let wmo_uid = 101;
    let m2_uid = 202;
    let baseline = Scene::with_models_and_lake(WEST, wmo_uid, m2_uid);
    bake_ok(&baseline);

    let mut dumped = Scene::with_models_and_lake(WEST, wmo_uid, m2_uid);
    let dump_dir = super::testkit::TempDir::new();
    let dump_target = dump_dir.path().join("nested").join("dump");
    assert!(!dump_target.exists());
    dumped.flags.debug_dump = Some(dump_target.clone());
    let (_, events) = bake_ok(&dumped);

    // Directory was created and holds 3 * 4 * 4 = 48 files with the exact names.
    let k = dumped.nav.subtiles_per_adt;
    let expected_files = usize::from(k) * usize::from(k) * 3;
    let actual_names = file_names(&dump_target);
    assert_eq!(actual_names.len(), expected_files);

    let mut seen_input_groups = BTreeSet::new();
    let mut seen_navmesh_groups = BTreeSet::new();
    let mut seen_paint_groups = BTreeSet::new();

    for sr in 0..k {
        for sc in 0..k {
            let stem = format!("{:02}_{:02}_{sc}_{sr}", WEST.x, WEST.y);
            let input_name = format!("{stem}.input.obj");
            let paints_name = format!("{stem}.paints.obj");
            let navmesh_name = format!("{stem}.navmesh.obj");
            assert!(actual_names.contains(&input_name), "missing {input_name}");
            assert!(actual_names.contains(&paints_name), "missing {paints_name}");
            assert!(
                actual_names.contains(&navmesh_name),
                "missing {navmesh_name}"
            );

            let input_text = fs::read_to_string(dump_target.join(&input_name)).unwrap();
            let (_, _, ig) = validate_obj(&input_text);
            seen_input_groups.extend(ig);

            let paints_text = fs::read_to_string(dump_target.join(&paints_name)).unwrap();
            let (_, _, pg) = validate_obj(&paints_text);
            seen_paint_groups.extend(pg);

            let navmesh_text = fs::read_to_string(dump_target.join(&navmesh_name)).unwrap();
            let (_, _, ng) = validate_obj(&navmesh_text);
            seen_navmesh_groups.extend(ng);
        }
    }

    for expected_group in [
        "terrain",
        &format!("wmo_{wmo_uid}_g0"),
        &format!("m2_{m2_uid}"),
        "liquid_ShallowWater",
    ] {
        assert!(
            seen_input_groups.contains(expected_group),
            "missing {expected_group} in {seen_input_groups:?}"
        );
    }
    assert!(
        seen_navmesh_groups.contains("area_Ground"),
        "{seen_navmesh_groups:?}"
    );
    assert!(
        !seen_paint_groups.is_empty(),
        "expected water paint prisms in {seen_paint_groups:?}"
    );

    let dump_event = events
        .iter()
        .find(|ev| ev.event == "navmesh.dump.written")
        .expect("navmesh.dump.written is logged");
    assert_eq!(dump_event.fields["map_id"], MAP_ID.to_string());
    assert_eq!(dump_event.fields["ax"], WEST.x.to_string());
    assert_eq!(dump_event.fields["ay"], WEST.y.to_string());
    assert_eq!(dump_event.fields["files"], expected_files.to_string());

    // Published index and tile files equal those of the run without --debug-dump.
    let strip_non_published =
        |mut map: std::collections::BTreeMap<String, Vec<u8>>| -> std::collections::BTreeMap<String, Vec<u8>> {
            map.retain(|key, _| !key.ends_with("report.json"));
            map
        };
    let base_root = baseline
        .nav_dir()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let dump_root = dumped
        .nav_dir()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    assert_eq!(
        strip_non_published(snapshot_dir(&base_root)),
        strip_non_published(snapshot_dir(&dump_root)),
        "--debug-dump must not alter published files or indexes"
    );
}

/// Builds a synthetic [`bakers::collision::TileCollision`] holding one WMO doodad source (parent uid 555, group 2)
/// and one terrain source.
///
/// # Returns
///
/// The synthetic collision gather.
fn doodad_tile_collision() -> bakers::collision::TileCollision {
    use bakers::collision::{
        PlacementKind, PlacementRow, TileCollision, TileCollisionStats, TriangleSource,
    };
    use wowread::world_frame::HorizontalBox;

    let bounds = HorizontalBox {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 10.0,
        max_y: 10.0,
    };
    TileCollision {
        map_id: 0,
        tile: WEST,
        core: bounds,
        bounds,
        vertices: Vec::new(),
        triangles: Vec::new(),
        sources: vec![
            TriangleSource::WmoDoodad {
                placement: 0,
                doodad: 3,
                model_file_id: 999,
                group: 2,
                group_flags: 0,
                triangle: 0,
            },
            TriangleSource::Terrain {
                tile: WEST,
                chunk: 0,
                cell: 0,
                fan: 0,
                impassable: false,
            },
        ],
        placements: vec![PlacementRow {
            kind: PlacementKind::Wmo,
            unique_id: 555,
            file_id: 1,
            position: [0.0; 3],
            rotation_deg: [0.0; 3],
            scale: 1.0,
            raw_scale: 1024,
            flags: 0,
            doodad_set: 0,
            stored_bounds: None,
            stored_extent_yd: None,
            collision_bounds: ([0.0; 3], [0.0; 3]),
        }],
        liquids: Vec::new(),
        impassable_chunks: Vec::new(),
        hole_chunks: Vec::new(),
        input_files: Vec::new(),
        stats: TileCollisionStats::default(),
    }
}

#[test]
fn pure_obj_writers_handle_empty_inputs_wmo_doodads_and_closed_paint_prisms() {
    use bakers::navsource::{InputPaint, InputSource, InputTriangle, NavInputItems};
    use navmesh::{SurfaceArea, SurfaceTriangle, WorldPoint};

    let empty_items = NavInputItems {
        triangles: Vec::new(),
        paints: Vec::new(),
    };
    let tc = doodad_tile_collision();

    // Empty inputs yield header-only text with no vertices, groups or faces.
    for text in [
        input_obj(&empty_items, &tc),
        paints_obj(&empty_items),
        navmesh_obj(&[]),
    ] {
        let (v, f, g) = validate_obj(&text);
        assert_eq!((v, f, g.len()), (0, 0, 0), "empty OBJ: {text}");
        assert!(text.starts_with("# "));
        assert_eq!(text.lines().filter(|l| l.starts_with("o ")).count(), 1);
    }

    // WMO doodad uses parent WMO unique id and group; groups are emitted in first-use order.
    let tri = [
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 1.0,
        },
        WorldPoint {
            x: 1.0,
            y: 0.0,
            z: 1.0,
        },
        WorldPoint {
            x: 0.0,
            y: 1.0,
            z: 1.0,
        },
    ];
    let items_with_doodad = NavInputItems {
        triangles: vec![
            InputTriangle {
                id: 0,
                v: tri,
                forced: None,
                source: InputSource::Collision(0),
            },
            InputTriangle {
                id: 1,
                v: tri,
                forced: None,
                source: InputSource::Collision(1),
            },
        ],
        paints: vec![InputPaint {
            id: 42,
            outline: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)],
            z_min: 1.0,
            z_max: 5.0,
            area: SurfaceArea::Hazard,
        }],
    };
    let (v, f, g) = validate_obj(&input_obj(&items_with_doodad, &tc));
    assert_eq!((v, f), (6, 2));
    assert_eq!(g, vec!["wmo_555_g2", "terrain"]);

    // Paint prism: n = 4 -> 2 * n = 8 vertices, 4 * n - 4 = 12 faces, every undirected edge shared by 2 faces.
    let p_text = paints_obj(&items_with_doodad);
    let (pv, pf, pg) = validate_obj(&p_text);
    assert_eq!((pv, pf), (8, 12));
    assert_eq!(pg, vec!["paint_Hazard_42"]);
    let mut edge_counts: std::collections::BTreeMap<(u32, u32), u32> =
        std::collections::BTreeMap::new();
    for line in p_text.lines().filter(|l| l.starts_with("f ")) {
        let idx: Vec<u32> = line
            .split_whitespace()
            .skip(1)
            .map(|t| t.parse::<u32>().unwrap())
            .collect();
        for &(a, b) in &[(idx[0], idx[1]), (idx[1], idx[2]), (idx[2], idx[0])] {
            let edge = if a < b { (a, b) } else { (b, a) };
            *edge_counts.entry(edge).or_insert(0) += 1;
        }
    }
    assert!(
        edge_counts.values().all(|&count| count == 2),
        "prism must be a closed manifold: {edge_counts:?}"
    );

    // navmesh_obj groups by area_{name} in first-use order.
    let nm_text = navmesh_obj(&[
        SurfaceTriangle {
            v: tri,
            area: SurfaceArea::Steep,
            indoor: false,
        },
        SurfaceTriangle {
            v: tri,
            area: SurfaceArea::Ground,
            indoor: false,
        },
    ]);
    let (nv, nf, ng) = validate_obj(&nm_text);
    assert_eq!((nv, nf), (6, 2));
    assert_eq!(ng, vec!["area_Steep", "area_Ground"]);
}

#[test]
fn diff_manifest_reports_added_removed_changed_and_settings_changed() {
    let m1 = Manifest {
        map_id: 0,
        ax: 32,
        ay: 32,
        core: [0.0; 4],
        border_yd: 2.0,
        settings_hash: 1,
        input_files: vec![(1, [0x11; 16]), (2, [0x22; 16])],
        links: Vec::new(),
        input_hash: [0xAA; 16],
    };
    let m2 = Manifest {
        map_id: 0,
        ax: 32,
        ay: 32,
        core: [0.0; 4],
        border_yd: 2.0,
        settings_hash: 2,
        input_files: vec![(2, [0x33; 16]), (3, [0x44; 16])],
        links: Vec::new(),
        input_hash: [0xBB; 16],
    };
    let d = diff_manifest(&m2, Some(&m1));
    assert_eq!(d["previous"], true);
    assert_eq!(d["settingsChanged"], true);
    assert_eq!(d["inputHashChanged"], true);
    assert_eq!(
        d["added"],
        serde_json::json!([[3, navmesh::hex(&[0x44; 16])]])
    );
    assert_eq!(
        d["removed"],
        serde_json::json!([[1, navmesh::hex(&[0x11; 16])]])
    );
    assert_eq!(
        d["changed"],
        serde_json::json!([[2, navmesh::hex(&[0x22; 16]), navmesh::hex(&[0x33; 16])]])
    );
}

#[test]
fn whpa_parallel_bake_is_deterministic_across_thread_counts_and_verifies_adts() {
    let mut single = Scene::new(&SQUARE);
    single.threads = 1;
    let (_, single_events) = bake_ok(&single);

    let mut parallel = Scene::new(&SQUARE);
    parallel.threads = 4;
    let (_, parallel_events) = bake_ok(&parallel);

    assert!(logged(&single_events, "navmesh.whpa.end"));
    assert!(logged(&parallel_events, "navmesh.whpa.end"));

    let idx_one = nav_index(&single);
    let idx_four = nav_index(&parallel);
    assert_eq!(idx_one.generation, idx_four.generation);
    let whpa_one = idx_one.whpa.as_ref().expect("single-thread WHPA ref");
    let whpa_four = idx_four.whpa.as_ref().expect("parallel WHPA ref");
    assert_eq!(whpa_one, whpa_four);

    let bytes_one = fs::read(single.nav_dir().join(&whpa_one.file)).unwrap();
    let bytes_four = fs::read(parallel.nav_dir().join(&whpa_four.file)).unwrap();
    assert_eq!(bytes_one, bytes_four);

    let graph = navmesh::WhpaGraph::decode(&bytes_one, MAP_ID, single.nav.settings_hash()).unwrap();
    assert_eq!(graph.adt_count(), 4);
    assert!(graph.portal_count() >= 16);
    assert!(graph.edge_count() > 0);

    let baked_adts: Vec<(AdtKey, [u8; 32])> = idx_one
        .adts
        .iter()
        .filter_map(|entry| match &entry.status {
            AdtStatus::Baked(baked) => Some((
                AdtKey {
                    ax: entry.ax,
                    ay: entry.ay,
                },
                baked.sha256,
            )),
            _ => None,
        })
        .collect();
    assert!(graph.verify_adts(&baked_adts).is_ok());
}
