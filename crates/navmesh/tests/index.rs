//! The nav and walk index files, the `WISL` reader and `NavIndex::world_spec`, through the public interface.

use navmesh::index::{
    AdtEntry, AdtFailure, AdtStatus, BakedAdt, CellStatus, FailureKind, IndexLink, IndexProblem,
    IndexSubtile, IslandsRef, NavIndex, WalkCell, WalkFile, WalkIndex, WhpaRef,
};
use navmesh::{
    AdtKey, Generation, IslandTable, NavError, NavSettings, NavWorld, SubtileKey, WorldPoint, hex,
    hex16, sha256,
};
use serde_json::Value;

const MAP: u32 = 9001;
const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// A synthetic SHA-256 made of one repeated byte.
fn sha(byte: u8) -> [u8; 32] {
    [byte; 32]
}

fn settings() -> NavSettings {
    NavSettings::product(4).unwrap()
}

fn subtile(sc: u8, sr: u8, z_min: f32, z_max: f32, polys: u32) -> IndexSubtile {
    IndexSubtile {
        sc,
        sr,
        z_min,
        z_max,
        polys,
    }
}

fn baked(ax: u8, ay: u8, byte: u8, subtiles: Vec<IndexSubtile>, links: Vec<u32>) -> BakedAdt {
    let digest = sha(byte);
    BakedAdt {
        file: format!("t/{ax:02}_{ay:02}-{}.wnav", hex16(&digest)),
        bytes: 91_234,
        sha256: digest,
        polys: subtiles.iter().map(|s| s.polys).sum(),
        subtiles,
        links,
    }
}

fn entry(ax: u8, ay: u8, input: Option<u8>, status: AdtStatus) -> AdtEntry {
    AdtEntry {
        ax,
        ay,
        input_hash: input.map(|byte| [byte; 16]),
        status,
    }
}

/// Recomputes the generation of `index` and stores it.
fn sealed(mut index: NavIndex) -> NavIndex {
    index.generation = index.compute_generation();
    index
}

/// An index with the four statuses, one link and a baked ADT of two sub-tiles.
fn sample() -> NavIndex {
    let settings = settings();
    let islands_sha = sha(7);
    let first = baked(
        32,
        48,
        0x0c,
        vec![subtile(0, 0, 10.5, 44.0, 3), subtile(2, 1, -20.25, 30.0, 2)],
        vec![1],
    );
    sealed(NavIndex {
        map_id: MAP,
        generation: Generation(0),
        settings_hash: settings.settings_hash(),
        settings,
        z_min: -20.25,
        z_max: 44.0,
        islands: IslandsRef {
            file: format!("islands-{}.wisl", hex16(&islands_sha)),
            bytes: 4096,
            sha256: islands_sha,
            count: 2,
        },
        whpa: None,
        adts: vec![
            entry(32, 48, Some(0x9e), AdtStatus::Baked(first)),
            entry(33, 48, Some(0x00), AdtStatus::Empty),
            entry(
                34,
                48,
                Some(0xff),
                AdtStatus::Failed(AdtFailure {
                    kind: FailureKind::TileCap,
                    sc: Some(2),
                    sr: Some(1),
                    detail: "polys 65535 >= 65535".to_string(),
                }),
            ),
            entry(35, 48, None, AdtStatus::Pending),
        ],
        links: vec![IndexLink {
            link_id: 1,
            geometry_hash: "0123456789abcdef".to_string(),
            a: WorldPoint {
                x: 10.0,
                y: 20.0,
                z: 5.3,
            },
            b: WorldPoint {
                x: 10.0,
                y: 20.0,
                z: 45.3,
            },
            radius_yd: 2.0,
            bidirectional: true,
            length_yd: 40.0,
            adts: vec![AdtKey { ax: 32, ay: 48 }],
        }],
        bake_trace_id: TRACE.to_string(),
    })
}

fn document(index: &NavIndex) -> Value {
    serde_json::from_slice(&index.to_json_bytes()).unwrap()
}

/// The problems of parsing `index` after `change` edited its JSON.
fn problems_after(index: &NavIndex, change: impl FnOnce(&mut Value)) -> Vec<IndexProblem> {
    let mut value = document(index);
    change(&mut value);
    NavIndex::parse(&serde_json::to_vec(&value).unwrap()).unwrap_err()
}

fn has(problems: &[IndexProblem], path: &str, problem: &str) -> bool {
    problems
        .iter()
        .any(|found| found.path == path && found.problem == problem)
}

const BAD_HEX: &str = "must be lowercase hex of the right length";

// Nav index

#[test]
fn an_index_round_trips_and_writes_the_same_bytes_twice() {
    let index = sample();
    let first = index.to_json_bytes();
    let parsed = NavIndex::parse(&first).unwrap();
    assert_eq!(parsed, index);
    assert_eq!(parsed.to_json_bytes(), first);
    assert_eq!(index.to_json_bytes(), first);
}

#[test]
fn the_canonical_json_is_compact_sorted_and_ends_with_one_newline() {
    let bytes = sample().to_json_bytes();
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert_ne!(bytes.get(bytes.len() - 2), Some(&b'\n'));
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.trim_end().contains('\n'));
    assert!(!text.contains(": ") && !text.contains(", "));
    assert!(text.starts_with("{\"adts\":[{\"ax\":32,\"ay\":48,\"bytes\":"));
    assert!(text.contains("\"format\":\"wnav\",\"frame\":\"client-world-yd\",\"generation\":\""));
    assert!(text.ends_with("\"version\":1,\"zMax\":44.0,\"zMin\":-20.25}\n"));
}

#[test]
fn the_index_holds_the_constants_and_all_eight_areas() {
    let value = document(&sample());
    assert_eq!(value["version"], 1);
    assert_eq!(value["format"], "wnav");
    assert_eq!(value["library"], "navmesh-rs 0.2.6 polyref64");
    assert_eq!(value["frame"], "client-world-yd");
    let areas = value["areas"].as_array().unwrap();
    assert_eq!(areas.len(), 8);
    assert_eq!(areas[0]["name"], "Fatigue");
    assert_eq!(areas[0]["defaultCost"], "ground/swim");
    assert_eq!(areas[3]["defaultCost"], Value::Null);
    assert_eq!(areas[6]["defaultCost"], "steepFactor");
    assert_eq!(areas[7]["defaultCost"], 1.0);
    assert_eq!(value["settings"]["borderCells"], 4);
}

#[test]
fn a_failure_without_a_sub_tile_round_trips_with_null_indices() {
    let mut index = sample();
    index.adts[2].status = AdtStatus::Failed(AdtFailure {
        kind: FailureKind::Library,
        sc: None,
        sr: None,
        detail: "x".to_string(),
    });
    let index = sealed(index);
    let parsed = NavIndex::parse(&index.to_json_bytes()).unwrap();
    assert_eq!(parsed, index);
    assert_eq!(document(&index)["adts"][2]["error"]["sc"], Value::Null);
}

#[test]
fn every_failure_kind_has_its_string_and_round_trips() {
    let kinds = [
        (FailureKind::TileCap, "tile_cap"),
        (FailureKind::VerticalSpan, "vertical_span"),
        (FailureKind::MemoryCap, "memory_cap"),
        (FailureKind::LinkOutOfReach, "link_out_of_reach"),
        (FailureKind::LinkUnattached, "link_unattached"),
        (FailureKind::BorderUnlinked, "border_unlinked"),
        (FailureKind::Reread, "reread"),
        (FailureKind::Gather, "gather"),
        (FailureKind::Library, "library"),
        (FailureKind::Input, "input"),
    ];
    for (kind, name) in kinds {
        assert_eq!(kind.as_str(), name);
        let mut index = sample();
        index.adts[2].status = AdtStatus::Failed(AdtFailure {
            kind,
            sc: None,
            sr: None,
            detail: String::new(),
        });
        let index = sealed(index);
        assert_eq!(NavIndex::parse(&index.to_json_bytes()).unwrap(), index);
    }
}

#[test]
fn an_index_without_baked_adts_has_a_zero_height_range() {
    let mut index = sample();
    index.adts.remove(0);
    index.links.clear();
    index.z_min = 0.0;
    index.z_max = 0.0;
    let index = sealed(index);
    assert_eq!(NavIndex::parse(&index.to_json_bytes()).unwrap(), index);
    let mut other = index.clone();
    other.z_max = 1.0;
    let problems = NavIndex::parse(&sealed(other).to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/zMax",
        "not the highest zMax of the baked sub-tiles"
    ));
}

#[test]
fn a_zmin_that_is_not_the_lowest_baked_subtile_zmin_is_refused() {
    let mut index = sample();
    index.z_min = 0.0;
    let problems = NavIndex::parse(&sealed(index).to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/zMin",
        "not the lowest zMin of the baked sub-tiles"
    ));
}

#[test]
fn input_that_is_not_an_index_document_is_refused() {
    for bytes in [&b""[..], b"not json", b"[]", b"3", b"null", b"{"] {
        let problems = NavIndex::parse(bytes).unwrap_err();
        assert!(!problems.is_empty());
    }
    let empty_object = NavIndex::parse(b"{}").unwrap_err();
    assert!(has(&empty_object, "/mapId", "missing field"));
    assert!(has(&empty_object, "/adts", "missing field"));
}

#[test]
fn a_missing_field_is_reported_at_its_pointer() {
    let problems = problems_after(&sample(), |value| {
        value.as_object_mut().unwrap().remove("mapId");
        value["islands"].as_object_mut().unwrap().remove("count");
        value["settings"]
            .as_object_mut()
            .unwrap()
            .remove("climbCells");
    });
    assert!(has(&problems, "/mapId", "missing field"));
    assert!(has(&problems, "/islands/count", "missing field"));
    assert!(has(&problems, "/settings/climbCells", "missing field"));
}

#[test]
fn a_field_of_the_wrong_type_or_range_is_reported() {
    let problems = problems_after(&sample(), |value| {
        value["mapId"] = Value::from("nine");
        value["zMin"] = Value::from("low");
        value["settings"]["indoorBits"] = Value::from(1);
        value["settings"]["cellsPerAdt"] = Value::from(70_000);
        value["adts"] = Value::from(3);
        value["bakeTraceId"] = Value::from(3);
    });
    assert!(has(&problems, "/mapId", "must be an unsigned integer"));
    assert!(has(&problems, "/zMin", "must be a number"));
    assert!(has(&problems, "/settings/indoorBits", "must be a boolean"));
    assert!(has(&problems, "/settings/cellsPerAdt", "out of range"));
    assert!(has(&problems, "/adts", "must be an array"));
    assert!(has(&problems, "/bakeTraceId", "must be a string"));
}

#[test]
fn the_constants_are_checked() {
    let index = sample();
    let problems = problems_after(&index, |value| {
        value["version"] = Value::from(2);
        value["format"] = Value::from("wwlk");
        value["library"] = Value::from("other 1.0");
        value["frame"] = Value::from("local");
        value["areas"][0]["name"] = Value::from("Lava");
    });
    for path in ["/version", "/format", "/library", "/frame"] {
        assert!(has(&problems, path, "unexpected value"), "{path}");
    }
    assert!(has(&problems, "/areas", "does not match the area table"));
    let seven = problems_after(&index, |value| {
        value["areas"].as_array_mut().unwrap().pop();
    });
    assert!(has(&seven, "/areas", "does not match the area table"));
}

#[test]
fn hex_values_must_be_lowercase_and_of_the_right_length() {
    let problems = problems_after(&sample(), |value| {
        value["settingsHash"] = Value::from("a1b2c3d4e5f6071");
        value["generation"] = Value::from("3F1C0A9E5B7D2C41");
        value["bakeTraceId"] = Value::from("4bf92f3577b34da6a3ce929d0e0e473");
        value["islands"]["sha256"] = Value::from(hex(&sha(7))[1..].to_string());
        value["adts"][0]["inputHash"] = Value::from("00");
        value["adts"][0]["sha256"] = Value::from(format!("{}g", &hex(&sha(12))[1..]));
        value["links"][0]["geometryHash"] = Value::from("0123456789ABCDEF");
    });
    for path in [
        "/settingsHash",
        "/generation",
        "/bakeTraceId",
        "/islands/sha256",
        "/adts/0/inputHash",
        "/adts/0/sha256",
        "/links/0/geometryHash",
    ] {
        assert!(has(&problems, path, BAD_HEX), "{path}: {problems:?}");
    }
}

#[test]
fn adts_must_be_sorted_and_unique() {
    let index = sample();
    let unsorted = problems_after(&index, |value| {
        value["adts"].as_array_mut().unwrap().swap(1, 2);
    });
    assert!(has(&unsorted, "/adts/2", "adts not sorted by (ay, ax)"));
    let duplicate = problems_after(&index, |value| {
        let copy = value["adts"][3].clone();
        value["adts"].as_array_mut().unwrap().push(copy);
    });
    assert!(has(&duplicate, "/adts/4", "duplicate ADT"));
    // Rows come before columns: (ax 40, ay 1) sorts before (ax 1, ay 2).
    let mut rows = sample();
    rows.adts = vec![
        entry(40, 1, None, AdtStatus::Pending),
        entry(1, 2, None, AdtStatus::Pending),
    ];
    rows.links.clear();
    rows.z_min = 0.0;
    rows.z_max = 0.0;
    let rows = sealed(rows);
    assert!(NavIndex::parse(&rows.to_json_bytes()).is_ok());
    let columns_first = problems_after(&rows, |value| {
        value["adts"].as_array_mut().unwrap().swap(0, 1);
    });
    assert!(has(
        &columns_first,
        "/adts/1",
        "adts not sorted by (ay, ax)"
    ));
}

#[test]
fn an_adt_index_above_63_is_refused() {
    let problems = problems_after(&sample(), |value| {
        value["adts"][3]["ax"] = Value::from(64);
    });
    assert!(has(&problems, "/adts/3", "ADT index above 63"));
}

#[test]
fn status_and_failure_kind_must_be_known() {
    let problems = problems_after(&sample(), |value| {
        value["adts"][1]["status"] = Value::from("done");
        value["adts"][2]["error"]["kind"] = Value::from("exploded");
    });
    assert!(has(&problems, "/adts/1/status", "unknown status"));
    assert!(has(&problems, "/adts/2/error/kind", "unknown failure kind"));
}

#[test]
fn each_status_requires_its_own_fields() {
    let index = sample();
    let no_sha = problems_after(&index, |value| {
        value["adts"][0].as_object_mut().unwrap().remove("sha256");
    });
    assert!(has(&no_sha, "/adts/0/sha256", "missing field"));
    let no_input = problems_after(&index, |value| {
        value["adts"][1]
            .as_object_mut()
            .unwrap()
            .remove("inputHash");
    });
    assert!(has(&no_input, "/adts/1/inputHash", "missing field"));
    let no_error = problems_after(&index, |value| {
        value["adts"][2].as_object_mut().unwrap().remove("error");
    });
    assert!(has(&no_error, "/adts/2/error", "missing field"));
    let no_subtiles = problems_after(&index, |value| {
        value["adts"][0]["subtiles"] = Value::Array(Vec::new());
    });
    assert!(has(&no_subtiles, "/adts/0/subtiles", "must not be empty"));
    // A failed ADT may omit its input hash; a malformed one is refused.
    let mut sparse = sample();
    sparse.adts[2].input_hash = None;
    assert!(NavIndex::parse(&sealed(sparse).to_json_bytes()).is_ok());
    let bad_hash = problems_after(&index, |value| {
        value["adts"][3]["inputHash"] = Value::from("zz");
    });
    assert!(has(&bad_hash, "/adts/3/inputHash", BAD_HEX));
}

#[test]
fn sub_tiles_and_link_ids_must_be_sorted_and_inside_the_grid() {
    let index = sample();
    let problems = problems_after(&index, |value| {
        value["adts"][0]["subtiles"]
            .as_array_mut()
            .unwrap()
            .swap(0, 1);
        value["adts"][0]["links"] = serde_json::json!([3, 3]);
    });
    assert!(has(
        &problems,
        "/adts/0/subtiles",
        "not sorted by (sr, sc) or repeated"
    ));
    assert!(has(&problems, "/adts/0/links", "not sorted or repeated"));
    let outside = problems_after(&index, |value| {
        value["adts"][0]["subtiles"][0]["sc"] = Value::from(4);
        value["adts"][2]["error"]["sr"] = Value::from(9);
    });
    assert!(has(
        &outside,
        "/adts/0/subtiles/0/sc",
        "sub-tile index not below k"
    ));
    assert!(has(
        &outside,
        "/adts/2/error/sr",
        "sub-tile index not below k"
    ));
}

/// `sample()` with the sub-tiles of its first baked ADT replaced.
fn sample_with_subtiles(subtiles: Vec<IndexSubtile>) -> NavIndex {
    let mut index = sample();
    let AdtStatus::Baked(adt) = &mut index.adts[0].status else {
        panic!("the first sample ADT is baked");
    };
    adt.polys = subtiles.iter().map(|s| s.polys).sum();
    adt.subtiles = subtiles;
    sealed(index)
}

#[test]
fn sub_tiles_are_ordered_by_row_then_column() {
    // Ascending by (sr, sc) but descending by (sc, sr).
    let ascending = vec![subtile(2, 0, -20.25, 30.0, 2), subtile(0, 1, 10.5, 44.0, 3)];
    let index = sample_with_subtiles(ascending.clone());
    assert_eq!(NavIndex::parse(&index.to_json_bytes()).unwrap(), index);
    let mut reversed = ascending;
    reversed.reverse();
    let problems = NavIndex::parse(&sample_with_subtiles(reversed).to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/adts/0/subtiles",
        "not sorted by (sr, sc) or repeated"
    ));
}

#[test]
fn a_repeated_sub_tile_is_refused() {
    let twice = vec![subtile(0, 0, -20.25, 44.0, 3), subtile(0, 0, 10.5, 30.0, 2)];
    let problems = NavIndex::parse(&sample_with_subtiles(twice).to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/adts/0/subtiles",
        "not sorted by (sr, sc) or repeated"
    ));
}

#[test]
fn a_baked_sub_tile_row_must_be_below_k() {
    let problems = problems_after(&sample(), |value| {
        value["adts"][0]["subtiles"][0]["sr"] = Value::from(4);
    });
    assert!(has(
        &problems,
        "/adts/0/subtiles/0/sr",
        "sub-tile index not below k"
    ));
}

#[test]
fn the_lowest_baked_zmin_is_accepted_and_the_first_is_not_taken() {
    // The first sub-tile has zMin 10.5; the lowest is -20.25.
    let index = sample();
    assert_eq!(NavIndex::parse(&index.to_json_bytes()).unwrap(), index);
    let mut first = sample();
    first.z_min = 10.5;
    let problems = NavIndex::parse(&sealed(first).to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/zMin",
        "not the lowest zMin of the baked sub-tiles"
    ));
}

/// `sample()` plus a second baked ADT (36,48) whose only sub-tile spans
/// `z_min..z_max`, with the index range set to `range`.
fn sample_with_second_adt(second: (f32, f32), range: (f32, f32)) -> NavIndex {
    let mut index = sample();
    let extra = baked(
        36,
        48,
        0x1d,
        vec![subtile(1, 1, second.0, second.1, 4)],
        vec![],
    );
    index
        .adts
        .push(entry(36, 48, Some(0x11), AdtStatus::Baked(extra)));
    index.z_min = range.0;
    index.z_max = range.1;
    sealed(index)
}

#[test]
fn the_height_range_spans_every_baked_adt() {
    // sample() spans -20.25..44.0; the second ADT lowers zMin and raises zMax.
    let index = sample_with_second_adt((-30.0, 50.0), (-30.0, 50.0));
    assert_eq!(NavIndex::parse(&index.to_json_bytes()).unwrap(), index);
    let first_only = sample_with_second_adt((-30.0, 50.0), (-20.25, 44.0));
    let problems = NavIndex::parse(&first_only.to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/zMin",
        "not the lowest zMin of the baked sub-tiles"
    ));
    assert!(has(
        &problems,
        "/zMax",
        "not the highest zMax of the baked sub-tiles"
    ));
}

#[test]
fn the_highest_zmax_may_be_in_a_later_subtile_or_adt() {
    // Second sub-tile of the first ADT holds the highest zMax.
    let high_second = sample_with_subtiles(vec![
        subtile(0, 0, 10.5, 44.0, 3),
        subtile(2, 1, -20.25, 50.0, 2),
    ]);
    let mut accepted = high_second.clone();
    accepted.z_max = 50.0;
    let accepted = sealed(accepted);
    assert_eq!(
        NavIndex::parse(&accepted.to_json_bytes()).unwrap(),
        accepted
    );
    let problems = NavIndex::parse(&high_second.to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/zMax",
        "not the highest zMax of the baked sub-tiles"
    ));
    // The first ADT holds the highest zMax, the second the lowest zMin.
    let split = sample_with_second_adt((-30.0, 20.0), (-30.0, 44.0));
    assert_eq!(NavIndex::parse(&split.to_json_bytes()).unwrap(), split);
    let wrong = sample_with_second_adt((-30.0, 20.0), (-20.25, 20.0));
    let problems = NavIndex::parse(&wrong.to_json_bytes()).unwrap_err();
    assert!(has(
        &problems,
        "/zMin",
        "not the lowest zMin of the baked sub-tiles"
    ));
    assert!(has(
        &problems,
        "/zMax",
        "not the highest zMax of the baked sub-tiles"
    ));
}

#[test]
fn a_baked_sub_tile_in_the_last_row_and_column_is_accepted() {
    // k is 4, so index 3 is the last valid one.
    let index = sample_with_subtiles(vec![
        subtile(0, 0, 10.5, 44.0, 3),
        subtile(3, 3, -20.25, 30.0, 2),
    ]);
    assert_eq!(NavIndex::parse(&index.to_json_bytes()).unwrap(), index);
}

#[test]
fn file_names_must_match_the_hashes() {
    let problems = problems_after(&sample(), |value| {
        value["adts"][0]["file"] = Value::from("t/../../etc/passwd");
        value["islands"]["file"] = Value::from("islands-0000000000000000.wisl");
    });
    assert!(has(
        &problems,
        "/adts/0/file",
        "file name does not match the ADT and sha256"
    ));
    assert!(has(
        &problems,
        "/islands/file",
        "file name does not match sha256"
    ));
}

#[test]
fn links_must_be_well_formed_and_sorted() {
    let mut index = sample();
    let mut second = index.links[0].clone();
    second.link_id = 2;
    index.links.push(second);
    let index = sealed(index);
    assert!(NavIndex::parse(&index.to_json_bytes()).is_ok());
    let unsorted = problems_after(&index, |value| {
        value["links"].as_array_mut().unwrap().swap(0, 1);
    });
    assert!(has(
        &unsorted,
        "/links/1",
        "links not sorted by linkId or repeated"
    ));
    let problems = problems_after(&index, |value| {
        value["links"][0]["a"] = serde_json::json!([1.0, 2.0]);
        value["links"][1]["adts"] = Value::Array(Vec::new());
    });
    assert!(has(&problems, "/links/0/a", "must have three numbers"));
    assert!(has(&problems, "/links/1/adts", "must not be empty"));
    let pairs = problems_after(&index, |value| {
        value["links"][0]["adts"] = serde_json::json!([[40, 1], [1, 1], [3]]);
    });
    assert!(has(
        &pairs,
        "/links/0/adts",
        "not sorted by (ay, ax) or repeated"
    ));
    assert!(has(&pairs, "/links/0/adts/2", "must be [ax, ay]"));
}

#[test]
fn a_wrong_generation_is_refused() {
    let problems = problems_after(&sample(), |value| {
        value["generation"] = Value::from("0000000000000001");
    });
    assert_eq!(
        problems,
        vec![IndexProblem {
            path: "/generation".to_string(),
            problem: "does not match the content",
        }]
    );
}

#[test]
fn settings_that_do_not_match_the_hash_are_refused() {
    let problems = problems_after(&sample(), |value| {
        value["settings"]["climbCells"] = Value::from(5);
    });
    assert!(has(
        &problems,
        "/settings",
        "settings do not match settingsHash"
    ));
}

#[test]
fn several_problems_are_reported_together() {
    let problems = problems_after(&sample(), |value| {
        value["version"] = Value::from(9);
        value["mapId"] = Value::from(-1);
        value["adts"][0]["file"] = Value::from("x");
        value["links"][0].as_object_mut().unwrap().remove("a");
        value["bakeTraceId"] = Value::from("short");
    });
    assert!(problems.len() >= 5, "{problems:?}");
    assert!(has(&problems, "/version", "unexpected value"));
    assert!(has(&problems, "/links/0/a", "missing field"));
    assert!(has(&problems, "/bakeTraceId", BAD_HEX));
}

#[test]
fn a_float_that_does_not_fit_is_refused() {
    let problems = problems_after(&sample(), |value| {
        value["zMax"] = serde_json::json!(1.0e300);
    });
    assert!(has(&problems, "/zMax", "out of range"));
}

// Generation

#[test]
fn the_generation_text_of_a_small_index_is_pinned() {
    let mut index = sample();
    index.links.clear();
    index.adts.truncate(2);
    let file = baked(32, 48, 0x0c, vec![subtile(0, 0, 1.0, 2.0, 1)], vec![]);
    index.adts[0] = entry(32, 48, Some(0x9e), AdtStatus::Baked(file));
    index.adts.push(entry(5, 2, None, AdtStatus::Pending));
    let text = format!(
        "wnav-generation-v1\nmap 9001\nsettings {:016x}\nadt 5 2 pending -\nadt 32 48 baked {}\nadt 33 48 empty -\nislands {}\n",
        settings().settings_hash(),
        "0c".repeat(32),
        "07".repeat(32),
    );
    let expected = hex16(&sha256(text.as_bytes()));
    assert_eq!(index.compute_generation().to_hex(), expected);
}

#[test]
fn a_link_adds_its_line_to_the_generation_text() {
    let mut index = sample();
    index.adts.clear();
    let text = format!(
        "wnav-generation-v1\nmap 9001\nsettings {:016x}\nlink 1 0123456789abcdef\nislands {}\n",
        settings().settings_hash(),
        "07".repeat(32),
    );
    let expected = hex16(&sha256(text.as_bytes()));
    assert_eq!(index.compute_generation().to_hex(), expected);
}

#[test]
fn one_changed_hash_changes_the_generation_and_reordering_does_not() {
    let index = sample();
    let base = index.compute_generation();
    assert_eq!(base, index.generation);

    let mut other_sha = index.clone();
    if let AdtStatus::Baked(file) = &mut other_sha.adts[0].status {
        file.sha256 = sha(0x0d);
    }
    assert_ne!(other_sha.compute_generation(), base);

    let mut other_islands = index.clone();
    other_islands.islands.sha256 = sha(8);
    assert_ne!(other_islands.compute_generation(), base);

    let mut other_status = index.clone();
    other_status.adts[3].status = AdtStatus::Empty;
    assert_ne!(other_status.compute_generation(), base);

    let mut other_link = index.clone();
    other_link.links[0].geometry_hash = "fedcba9876543210".to_string();
    assert_ne!(other_link.compute_generation(), base);

    let mut other_map = index.clone();
    other_map.map_id += 1;
    assert_ne!(other_map.compute_generation(), base);

    let mut other_settings = index.clone();
    other_settings.settings_hash ^= 1;
    assert_ne!(other_settings.compute_generation(), base);

    let mut reordered = index.clone();
    reordered.adts.reverse();
    assert_eq!(reordered.compute_generation(), base);

    // Facts the text leaves out do not move the generation.
    let mut quiet = index.clone();
    quiet.bake_trace_id = "0".repeat(32);
    quiet.islands.bytes += 1;
    assert_eq!(quiet.compute_generation(), base);

    // Adding or changing whpa changes the generation and pins the whpa line in the generation text.
    let mut with_whpa = index;
    let whpa_sha = sha(0x55);
    with_whpa.whpa = Some(WhpaRef {
        file: format!("hpa-{}.whpa", hex16(&whpa_sha)),
        bytes: 128,
        sha256: whpa_sha,
        portals: 4,
        edges: 6,
    });
    with_whpa.generation = with_whpa.compute_generation();
    assert_ne!(with_whpa.generation, base);
    assert_eq!(
        NavIndex::parse(&with_whpa.to_json_bytes()).unwrap(),
        with_whpa
    );

    let mut whpa_text_index = with_whpa.clone();
    whpa_text_index.adts.clear();
    whpa_text_index.links.clear();
    let expected_text = format!(
        "wnav-generation-v1\nmap 9001\nsettings {:016x}\nislands {}\nwhpa {}\n",
        settings().settings_hash(),
        "07".repeat(32),
        "55".repeat(32),
    );
    assert_eq!(
        whpa_text_index.compute_generation().to_hex(),
        hex16(&sha256(expected_text.as_bytes()))
    );

    let bad_whpa = problems_after(&with_whpa, |value| {
        value["whpa"]["file"] = Value::from("hpa-0000000000000000.whpa");
        value["whpa"]["portals"] = Value::from("four");
    });
    assert!(has(
        &bad_whpa,
        "/whpa/file",
        "file name does not match sha256"
    ));
    assert!(has(
        &bad_whpa,
        "/whpa/portals",
        "must be an unsigned integer"
    ));
}

// WISL

/// One ADT of a hand-built `WISL` file: `(polygon count, runs)` per sub-tile.
struct WislAdt {
    ax: u8,
    ay: u8,
    sha: [u8; 32],
    subtiles: Vec<(u16, Vec<(u32, u16)>)>,
}

fn wisl_body(adt: &WislAdt) -> Vec<u8> {
    let mut body = Vec::new();
    for (polys, runs) in &adt.subtiles {
        body.extend_from_slice(&polys.to_le_bytes());
        body.extend_from_slice(&u16::try_from(runs.len()).unwrap().to_le_bytes());
        for (island, count) in runs {
            body.extend_from_slice(&island.to_le_bytes());
            body.extend_from_slice(&count.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
        }
    }
    body
}

fn wisl(map: u32, islands: u32, hash: u64, adts: &[WislAdt]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"WISL");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&map.to_le_bytes());
    out.extend_from_slice(&islands.to_le_bytes());
    out.extend_from_slice(&u32::try_from(adts.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&hash.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut offset = u32::try_from(32 + 44 * adts.len()).unwrap();
    let bodies: Vec<Vec<u8>> = adts.iter().map(wisl_body).collect();
    for (adt, body) in adts.iter().zip(&bodies) {
        out.push(adt.ax);
        out.push(adt.ay);
        out.extend_from_slice(&u16::try_from(adt.subtiles.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&adt.sha);
        out.extend_from_slice(&offset.to_le_bytes());
        let length = u32::try_from(body.len()).unwrap();
        out.extend_from_slice(&length.to_le_bytes());
        offset += length;
    }
    for body in &bodies {
        out.extend_from_slice(body);
    }
    out
}

/// The `WISL` file that matches [`sample`]: its baked ADT has two sub-tiles of 3 and 2 polygons.
fn sample_wisl() -> Vec<u8> {
    wisl(
        MAP,
        2,
        settings().settings_hash(),
        &[WislAdt {
            ax: 32,
            ay: 48,
            sha: sha(0x0c),
            subtiles: vec![(3, vec![(0, 2), (1, 1)]), (2, vec![(1, 2)])],
        }],
    )
}

fn decode(bytes: &[u8]) -> Result<IslandTable, NavError> {
    IslandTable::decode(bytes, MAP, settings().settings_hash())
}

#[test]
fn a_wisl_file_decodes_to_its_runs() {
    let table = decode(&sample_wisl()).unwrap();
    assert_eq!(table.count(), 2);
    // The sub-tiles sit on provisional grid places until `world_spec` places them.
    let first = SubtileKey {
        adt: AdtKey { ax: 32, ay: 48 },
        sc: 0,
        sr: 0,
    };
    let islands: Vec<Option<u32>> = (0..4).map(|poly| table.island(first, poly)).collect();
    assert_eq!(islands, [Some(0), Some(0), Some(1), None]);
    let second = SubtileKey { sc: 1, ..first };
    assert_eq!(table.island(second, 1), Some(1));
    assert!(table.heap_bytes() > 0);
}

#[test]
fn an_empty_wisl_file_decodes() {
    let table = decode(&wisl(MAP, 0, settings().settings_hash(), &[])).unwrap();
    assert_eq!(table.count(), 0);
}

/// Overwrites `bytes` at `at`.
fn patched(mut bytes: Vec<u8>, at: usize, with: &[u8]) -> Vec<u8> {
    bytes[at..at + with.len()].copy_from_slice(with);
    bytes
}

#[test]
fn every_header_rule_of_wisl_is_enforced() {
    let good = sample_wisl();
    let hash = settings().settings_hash();
    assert!(matches!(decode(&[]), Err(NavError::BadMagic)));
    assert!(matches!(decode(b"WIS"), Err(NavError::BadMagic)));
    let wrong_magic = patched(good.clone(), 0, b"WNAV");
    assert!(matches!(decode(&wrong_magic), Err(NavError::BadMagic)));
    assert!(matches!(decode(b"WISL"), Err(NavError::Truncated)));
    assert!(matches!(decode(&good[..31]), Err(NavError::Truncated)));
    let version = patched(good.clone(), 4, &2u16.to_le_bytes());
    assert!(matches!(
        decode(&version),
        Err(NavError::UnsupportedVersion(2))
    ));
    let header = patched(good.clone(), 6, &33u16.to_le_bytes());
    assert!(matches!(
        decode(&header),
        Err(NavError::BadLayout("islands header size"))
    ));
    assert!(matches!(
        IslandTable::decode(&good, MAP + 1, hash),
        Err(NavError::WrongMap)
    ));
    assert!(matches!(
        IslandTable::decode(&good, MAP, hash ^ 1),
        Err(NavError::SettingsMismatch)
    ));
    let reserved = patched(good, 28, &1u32.to_le_bytes());
    assert!(matches!(
        decode(&reserved),
        Err(NavError::BadLayout("islands reserved field"))
    ));
}

#[test]
fn every_record_and_body_rule_of_wisl_is_enforced() {
    let good = sample_wisl();
    // Record at 32: ax 32, ay 33, sub-tile count 34, sha 36, offset 68, length 72; the body starts at 76.
    assert!(matches!(decode(&good[..40]), Err(NavError::Truncated)));
    let huge_count = patched(good.clone(), 16, &u32::MAX.to_le_bytes());
    assert!(matches!(decode(&huge_count), Err(NavError::Truncated)));
    let bad_adt = patched(good.clone(), 33, &[64]);
    assert!(matches!(
        decode(&bad_adt),
        Err(NavError::BadLayout("islands ADT index"))
    ));
    let many = patched(good.clone(), 34, &65u16.to_le_bytes());
    assert!(matches!(
        decode(&many),
        Err(NavError::BadLayout("islands sub-tile count"))
    ));
    let gap = patched(good.clone(), 68, &77u32.to_le_bytes());
    assert!(matches!(
        decode(&gap),
        Err(NavError::BadLayout("islands body offset"))
    ));
    let long = patched(good.clone(), 72, &u32::MAX.to_le_bytes());
    assert!(matches!(decode(&long), Err(NavError::Truncated)));
    // The body is shorter than its content: cut it and shrink the length.
    let mut shorter = good.clone();
    shorter.truncate(shorter.len() - 4);
    let length = u32::try_from(shorter.len() - 76).unwrap();
    let shorter = patched(shorter, 72, &length.to_le_bytes());
    assert!(matches!(
        decode(&shorter),
        Err(NavError::BadLayout("islands body"))
    ));
    // The body is longer than its content.
    let mut longer = good.clone();
    longer.push(0);
    let length = u32::try_from(longer.len() - 76).unwrap();
    let longer = patched(longer, 72, &length.to_le_bytes());
    assert!(matches!(
        decode(&longer),
        Err(NavError::BadLayout("islands body"))
    ));
    // Bytes after the last body.
    let mut trailing = good.clone();
    trailing.push(0);
    assert!(matches!(
        decode(&trailing),
        Err(NavError::BadLayout("islands trailing bytes"))
    ));
    // The reserved field of the first run: polys 2, runs 2, then island 4, count 2, reserved 2.
    let reserved = patched(good.clone(), 76 + 4 + 6, &1u16.to_le_bytes());
    assert!(matches!(
        decode(&reserved),
        Err(NavError::BadLayout("islands run reserved field"))
    ));
    // A run count that cannot fit in the body.
    let runs = patched(good, 76 + 2, &500u16.to_le_bytes());
    assert!(matches!(
        decode(&runs),
        Err(NavError::BadLayout("islands body"))
    ));
}

#[test]
fn the_table_rules_apply_to_a_decoded_file() {
    let hash = settings().settings_hash();
    let adt = |ax, ay, runs| WislAdt {
        ax,
        ay,
        sha: sha(1),
        subtiles: vec![(2, runs)],
    };
    let bad_island = wisl(MAP, 1, hash, &[adt(1, 1, vec![(1, 2)])]);
    assert!(matches!(
        decode(&bad_island),
        Err(NavError::BadLayout("islands island id"))
    ));
    let bad_sum = wisl(MAP, 1, hash, &[adt(1, 1, vec![(0, 1)])]);
    assert!(matches!(
        decode(&bad_sum),
        Err(NavError::BadLayout("islands runs do not sum"))
    ));
    let unsorted = wisl(
        MAP,
        1,
        hash,
        &[adt(1, 2, vec![(0, 2)]), adt(1, 1, vec![(0, 2)])],
    );
    assert!(matches!(
        decode(&unsorted),
        Err(NavError::BadLayout("islands ADTs unsorted or repeated"))
    ));
    let sorted = wisl(
        MAP,
        1,
        hash,
        &[adt(5, 1, vec![(0, 2)]), adt(1, 2, vec![(0, 2)])],
    );
    assert!(decode(&sorted).is_ok());
}

/// A small deterministic generator for the fuzz tests.
struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(bound).unwrap()).unwrap()
    }
}

/// A copy of `bytes` with a few bytes changed, and sometimes cut short or extended.
fn mutated(bytes: &[u8], random: &mut Xorshift) -> Vec<u8> {
    let mut out = bytes.to_vec();
    for _ in 0..=random.below(4) {
        let at = random.below(out.len());
        out[at] = u8::try_from(random.next() & 0xff).unwrap();
    }
    match random.below(4) {
        0 => out.truncate(random.below(out.len())),
        1 => out.push(0),
        _ => {}
    }
    out
}

#[test]
fn damaged_wisl_files_never_panic() {
    let good = sample_wisl();
    let mut random = Xorshift(0x2545_f491_4f6c_dd1d);
    for _ in 0..3000 {
        let damaged = mutated(&good, &mut random);
        let _ = decode(&damaged);
    }
    for length in 0..good.len() {
        assert!(decode(&good[..length]).is_err());
    }
}

#[test]
fn damaged_index_files_never_panic() {
    let nav = sample().to_json_bytes();
    let walk = sample_walk().to_json_bytes();
    let mut random = Xorshift(0x9e37_79b9_7f4a_7c15);
    for _ in 0..3000 {
        let _ = NavIndex::parse(&mutated(&nav, &mut random));
        let _ = WalkIndex::parse(&mutated(&walk, &mut random));
    }
    for length in 0..nav.len() - 1 {
        assert!(NavIndex::parse(&nav[..length]).is_err());
    }
}

// world_spec

#[test]
fn world_spec_carries_the_baked_adts_and_places_the_islands() {
    let index = sample();
    let spec = index.world_spec(&sample_wisl()).unwrap();
    assert_eq!(spec.map_id, MAP);
    assert_eq!(spec.generation, index.generation);
    assert_eq!(spec.settings, settings());
    assert_eq!((spec.z_min, spec.z_max), (-20.25, 44.0));
    assert_eq!(spec.baked.len(), 1);
    assert_eq!(spec.baked[0].adt, AdtKey { ax: 32, ay: 48 });
    assert_eq!(spec.baked[0].sha256, sha(0x0c));
    assert_eq!(spec.baked[0].subtiles, vec![(0, 0), (2, 1)]);
    let second = SubtileKey {
        adt: AdtKey { ax: 32, ay: 48 },
        sc: 2,
        sr: 1,
    };
    assert_eq!(spec.islands.island(second, 1), Some(1));
    let provisional = SubtileKey {
        sc: 1,
        sr: 0,
        ..second
    };
    assert_eq!(spec.islands.island(provisional, 0), None);
    assert!(NavWorld::new(spec).is_ok());
}

#[test]
fn world_spec_refuses_settings_that_are_not_a_product() {
    let mut index = sample();
    let mut custom = settings();
    custom.climb_cells = 5;
    index.settings = custom;
    index.settings_hash = custom.settings_hash();
    let index = sealed(index);
    assert!(matches!(
        index.world_spec(&sample_wisl()),
        Err(NavError::SettingsMismatch)
    ));
}

#[test]
fn world_spec_passes_on_the_islands_errors() {
    let index = sample();
    assert!(matches!(index.world_spec(b"nope"), Err(NavError::BadMagic)));
    let other_map = wisl(MAP + 1, 2, settings().settings_hash(), &[]);
    assert!(matches!(
        index.world_spec(&other_map),
        Err(NavError::WrongMap)
    ));
}

#[test]
fn world_spec_refuses_islands_that_disagree_with_the_index() {
    let index = sample();
    let hash = settings().settings_hash();
    let adt = |subtiles| WislAdt {
        ax: 32,
        ay: 48,
        sha: sha(0x0c),
        subtiles,
    };
    let one_subtile = wisl(MAP, 2, hash, &[adt(vec![(3, vec![(0, 3)])])]);
    assert!(matches!(
        index.world_spec(&one_subtile),
        Err(NavError::BadLayout("islands sub-tile count"))
    ));
    let other_polys = wisl(
        MAP,
        2,
        hash,
        &[adt(vec![(3, vec![(0, 3)]), (1, vec![(0, 1)])])],
    );
    assert!(matches!(
        index.world_spec(&other_polys),
        Err(NavError::BadLayout("islands polygon count"))
    ));
    let missing = wisl(MAP, 2, hash, &[]);
    assert!(matches!(
        index.world_spec(&missing),
        Err(NavError::BadLayout("islands"))
    ));
    // Index sub-tiles that are not sorted cannot be placed.
    let mut unsorted = sample();
    if let AdtStatus::Baked(file) = &mut unsorted.adts[0].status {
        file.subtiles.swap(0, 1);
    }
    let swapped_wisl = wisl(
        MAP,
        2,
        hash,
        &[adt(vec![(2, vec![(1, 2)]), (3, vec![(0, 2), (1, 1)])])],
    );
    assert!(matches!(
        unsorted.world_spec(&swapped_wisl),
        Err(NavError::BadLayout(
            "islands sub-tiles unsorted or repeated"
        ))
    ));
}

#[test]
fn an_index_without_baked_adts_makes_an_empty_spec() {
    let mut index = sample();
    index.adts.remove(0);
    let islands = wisl(MAP, 1, settings().settings_hash(), &[]);
    let spec = index.world_spec(&islands).unwrap();
    assert!(spec.baked.is_empty());
}

// Walk index

fn walk_file(wx: u16, wy: u16, byte: u8) -> WalkFile {
    let digest = sha(byte);
    WalkFile {
        name: format!("{wx}_{wy}-{}.wwlk", hex16(&digest)),
        bytes: 2048,
        sha256: digest,
    }
}

fn cell(wx: u16, wy: u16, status: CellStatus, byte: Option<u8>) -> WalkCell {
    WalkCell {
        wx,
        wy,
        ax: 32,
        ay: 48,
        status,
        file: byte.map(|value| walk_file(wx, wy, value)),
    }
}

fn sample_walk() -> WalkIndex {
    WalkIndex {
        map_id: MAP,
        nav_generation: Generation(0x3f1c_0a9e_5b7d_2c41),
        settings_hash: settings().settings_hash(),
        cells: vec![
            cell(5, 0, CellStatus::Baked, Some(1)),
            cell(9, 0, CellStatus::Empty, Some(2)),
            cell(2, 1, CellStatus::Failed, None),
            cell(3, 1, CellStatus::Pending, None),
        ],
    }
}

fn walk_problems_after(change: impl FnOnce(&mut Value)) -> Vec<IndexProblem> {
    let mut value: Value = serde_json::from_slice(&sample_walk().to_json_bytes()).unwrap();
    change(&mut value);
    WalkIndex::parse(&serde_json::to_vec(&value).unwrap()).unwrap_err()
}

#[test]
fn a_walk_index_round_trips_with_the_same_bytes() {
    let index = sample_walk();
    let bytes = index.to_json_bytes();
    assert_eq!(bytes.last(), Some(&b'\n'));
    let parsed = WalkIndex::parse(&bytes).unwrap();
    assert_eq!(parsed, index);
    assert_eq!(parsed.to_json_bytes(), bytes);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["format"], "wwlk");
    assert!(value["cells"][2].get("file").is_none());
    assert!(value["cells"][2].get("sha256").is_none());
    assert_eq!(value["navGeneration"], "3f1c0a9e5b7d2c41");
}

#[test]
fn a_walk_index_without_cells_round_trips() {
    let mut index = sample_walk();
    index.cells.clear();
    assert_eq!(WalkIndex::parse(&index.to_json_bytes()).unwrap(), index);
}

#[test]
fn walk_cells_must_be_sorted_by_row_then_column_and_unique() {
    let unsorted = walk_problems_after(|value| {
        value["cells"].as_array_mut().unwrap().swap(1, 2);
    });
    assert!(has(&unsorted, "/cells/2", "cells not sorted by (wy, wx)"));
    let duplicate = walk_problems_after(|value| {
        let copy = value["cells"][3].clone();
        value["cells"].as_array_mut().unwrap().push(copy);
    });
    assert!(has(&duplicate, "/cells/4", "duplicate cell"));
}

#[test]
fn walk_files_follow_the_status() {
    let no_file = walk_problems_after(|value| {
        value["cells"][0].as_object_mut().unwrap().remove("file");
        value["cells"][1].as_object_mut().unwrap().remove("sha256");
    });
    assert!(has(&no_file, "/cells/0/file", "missing field"));
    assert!(has(&no_file, "/cells/1/sha256", "missing field"));
    let wrong_name = walk_problems_after(|value| {
        value["cells"][0]["file"] = Value::from("5_0-0000000000000000.wwlk");
    });
    assert!(has(
        &wrong_name,
        "/cells/0/file",
        "file name does not match the cell and sha256"
    ));
    // A failed cell never carries a file: members the format does not know are ignored.
    let mut index = sample_walk();
    index.cells[2].file = Some(walk_file(2, 1, 3));
    let parsed = WalkIndex::parse(&index.to_json_bytes()).unwrap();
    assert!(parsed.cells[2].file.is_none());
}

#[test]
fn the_walk_header_is_checked() {
    let problems = walk_problems_after(|value| {
        value["version"] = Value::from(2);
        value["format"] = Value::from("wnav");
        value["navGeneration"] = Value::from("xyz");
        value["settingsHash"] = Value::from(1);
        value["mapId"] = Value::from(-4);
        value["cells"][0]["status"] = Value::from("done");
        value["cells"][1]["wx"] = Value::from(70_000);
        value["cells"][3]["ax"] = Value::from(64);
    });
    assert!(has(&problems, "/version", "unexpected value"));
    assert!(has(&problems, "/format", "unexpected value"));
    assert!(has(&problems, "/navGeneration", BAD_HEX));
    assert!(has(&problems, "/settingsHash", "must be a string"));
    assert!(has(&problems, "/mapId", "must be an unsigned integer"));
    assert!(has(&problems, "/cells/0/status", "unknown status"));
    assert!(has(&problems, "/cells/1/wx", "out of range"));
    assert!(has(&problems, "/cells/3", "ADT index above 63"));
}

#[test]
fn input_that_is_not_a_walk_index_is_refused() {
    for bytes in [&b""[..], b"x", b"[]", b"{}"] {
        assert!(WalkIndex::parse(bytes).is_err());
    }
    let problems = walk_problems_after(|value| {
        value["cells"] = Value::from("none");
    });
    assert!(has(&problems, "/cells", "must be an array"));
    let missing = walk_problems_after(|value| {
        value.as_object_mut().unwrap().remove("cells");
    });
    assert!(has(&missing, "/cells", "missing field"));
}
