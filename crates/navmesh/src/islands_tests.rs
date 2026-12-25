//! Tests of the labelling pass and the `WISL` writer over synthetic floors baked in the test, never from game data.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};

use crate::error::NavError;
use crate::frame::{AdtKey, SubtileKey};
use crate::hash::sha256;
use crate::index::{AdtEntry, AdtStatus, BakedAdt, IndexSubtile, IslandsRef, NavIndex};
use crate::islands::{AdtBytes, IslandTable, label_islands};
use crate::settings::NavSettings;
use crate::testkit::{self, Scene, point};
use crate::wnav::parse_wnav;
use crate::world::{BakedAdtSpec, Generation, NavWorld, PolyKey, WorldSpec};

/// The map of the fixtures.
const MAP: u32 = 9;

/// The staged files of a run, by ADT.
struct Files(BTreeMap<AdtKey, Vec<u8>>);

impl AdtBytes for Files {
    fn read(&self, adt: AdtKey) -> Result<Vec<u8>, NavError> {
        self.0.get(&adt).cloned().ok_or(NavError::NotKnown(adt))
    }
}

/// The files and the `(adt, sha256)` list of baked ADTs.
fn staged(files: &[(AdtKey, Vec<u8>)]) -> (Files, Vec<(AdtKey, [u8; 32])>) {
    let list = files
        .iter()
        .map(|(adt, bytes)| (*adt, sha256(bytes)))
        .collect();
    (Files(files.iter().cloned().collect()), list)
}

/// Labels `files` with `settings`.
fn label(settings: &NavSettings, files: &[(AdtKey, Vec<u8>)]) -> Result<IslandTable, NavError> {
    let (source, list) = staged(files);
    label_islands(MAP, settings, &list, &source)
}

/// The island of every polygon of `files` in the `(ay, ax, sr, sc, polygon)` order of the labelling.
fn islands_of(table: &IslandTable, files: &[(AdtKey, Vec<u8>)]) -> Vec<u32> {
    let mut keys = Vec::new();
    for (adt, bytes) in files {
        for record in parse_wnav(bytes).unwrap().records {
            for poly in 0..record.poly_count {
                keys.push((adt.ay, adt.ax, record.sr, record.sc, poly));
            }
        }
    }
    keys.sort_unstable();
    keys.iter()
        .map(|&(ay, ax, sr, sc, poly)| {
            let sub = SubtileKey {
                adt: AdtKey { ax, ay },
                sc,
                sr,
            };
            table.island(sub, poly).unwrap()
        })
        .collect()
}

/// The middle of the core box of sub-tile `(sc, sr)` of the scene ADT.
fn middle(sc: u8, sr: u8) -> (f32, f32) {
    let core = testkit::core_box(sc, sr);
    (
        testkit::narrow(f64::midpoint(core.min_x, core.max_x)),
        testkit::narrow(f64::midpoint(core.min_y, core.max_y)),
    )
}

/// Two small floors in the neighbouring sub-tiles `(0, 0)` and `(1, 0)` of the scene ADT, far apart, joined by a
/// link when `joined`.
fn two_platforms(settings: &NavSettings, joined: bool) -> Vec<(AdtKey, Vec<u8>)> {
    let mut scene = Scene::new();
    let (ax, ay) = middle(0, 0);
    let (bx, by) = middle(1, 0);
    scene.floor(ax - 10.0, ay - 10.0, ax + 10.0, ay + 10.0, 0.0);
    scene.floor(bx - 10.0, by - 10.0, bx + 10.0, by + 10.0, 0.0);
    if joined {
        scene.link(1, point(ax, ay, 0.0), point(bx, by, 0.0));
    }
    testkit::scene_files(MAP, &scene, &[testkit::adt()], settings, None)
}

#[test]
fn two_separated_platforms_get_different_ids_and_a_link_makes_them_one() {
    let settings = testkit::settings(1);
    let apart = two_platforms(&settings, false);
    let table = label(&settings, &apart).unwrap();
    assert_eq!(table.count(), 2);
    let first = SubtileKey {
        adt: testkit::adt(),
        sc: 0,
        sr: 0,
    };
    let second = SubtileKey {
        adt: testkit::adt(),
        sc: 1,
        sr: 0,
    };
    assert_eq!(table.island(first, 0), Some(0));
    assert_eq!(table.island(second, 0), Some(1));

    let joined = two_platforms(&settings, true);
    let table = label(&settings, &joined).unwrap();
    assert_eq!(table.count(), 1);
    for (adt, bytes) in &joined {
        for record in parse_wnav(bytes).unwrap().records {
            let sub = SubtileKey {
                adt: *adt,
                sc: record.sc,
                sr: record.sr,
            };
            for poly in 0..record.poly_count {
                assert_eq!(table.island(sub, poly), Some(0));
            }
        }
    }
}

/// Coarse settings: a 2.7 yd cell and 50 cells per sub-tile, so a 3 by 3 ADT fixture bakes fast.
fn coarse() -> NavSettings {
    NavSettings {
        cells_per_adt: 200,
        cell_height_yd: 0.5,
        agent_radius_cells: 1,
        agent_height_cells: 6,
        climb_cells: 13,
        ..testkit::settings(1)
    }
}

/// A 3 by 3 ADT fixture around the scene ADT: a strip across three ADTs, a platform in a corner ADT and a platform
/// in the opposite corner joined to the strip by a link when `joined`.
fn grid(settings: &NavSettings, joined: bool) -> Vec<(AdtKey, Vec<u8>)> {
    let mut scene = Scene::new();
    scene.floor(-120.0, -1000.0, -20.0, 500.0, 0.0);
    scene.floor(100.0, 100.0, 200.0, 200.0, 0.0);
    scene.floor(-900.0, -900.0, -800.0, -800.0, 0.0);
    scene.floor(-240.0, -560.0, -200.0, -520.0, 0.0);
    if joined {
        scene.link(7, point(-70.0, -520.0, 0.0), point(-220.0, -545.0, 0.0));
    }
    let mut adts = Vec::new();
    for ay in 31..=33 {
        for ax in 31..=33 {
            adts.push(AdtKey { ax, ay });
        }
    }
    testkit::scene_files(MAP, &scene, &adts, settings, None)
}

/// The labels of every polygon of `files` by flood fill over one world that holds every ADT.
fn whole_map(settings: &NavSettings, files: &[(AdtKey, Vec<u8>)]) -> Vec<u32> {
    let borrowed: Vec<(AdtKey, &[u8])> = files
        .iter()
        .map(|(adt, bytes)| (*adt, bytes.as_slice()))
        .collect();
    let spec = WorldSpec {
        map_id: MAP,
        settings: *settings,
        generation: Generation(0),
        z_min: -50.0,
        z_max: 200.0,
        baked: files
            .iter()
            .map(|(adt, bytes)| BakedAdtSpec {
                adt: *adt,
                sha256: sha256(bytes),
                subtiles: parse_wnav(bytes)
                    .unwrap()
                    .records
                    .iter()
                    .map(|record| (record.sc, record.sr))
                    .collect(),
            })
            .collect(),
        islands: IslandTable::single_island(MAP, &borrowed).unwrap(),
    };
    let mut world = NavWorld::new(spec).unwrap();
    for (adt, bytes) in files {
        let prepared = world.prepare(*adt, bytes.clone()).unwrap();
        world.commit(prepared).unwrap();
    }
    let order = |key: &PolyKey| {
        (
            key.sub.adt.ay,
            key.sub.adt.ax,
            key.sub.sr,
            key.sub.sc,
            key.index,
        )
    };
    let mut neighbours: BTreeMap<(u8, u8, u8, u8, u32), Vec<PolyKey>> = BTreeMap::new();
    for (adt, bytes) in files {
        for record in parse_wnav(bytes).unwrap().records {
            for index in 0..record.poly_count {
                let key = PolyKey {
                    sub: SubtileKey {
                        adt: *adt,
                        sc: record.sc,
                        sr: record.sr,
                    },
                    index,
                };
                neighbours.entry(order(&key)).or_default();
            }
        }
        for (from, to) in world.polygon_links(*adt).unwrap() {
            neighbours.entry(order(&from)).or_default().push(to);
            neighbours.entry(order(&to)).or_default().push(from);
        }
    }
    let mut label: BTreeMap<(u8, u8, u8, u8, u32), u32> = BTreeMap::new();
    let mut next = 0;
    let starts: Vec<_> = neighbours.keys().copied().collect();
    for start in starts {
        if label.contains_key(&start) {
            continue;
        }
        label.insert(start, next);
        let mut queue = VecDeque::from([start]);
        while let Some(current) = queue.pop_front() {
            for other in &neighbours[&current] {
                let key = order(other);
                if let Entry::Vacant(slot) = label.entry(key) {
                    slot.insert(next);
                    queue.push_back(key);
                }
            }
        }
        next += 1;
    }
    label.values().copied().collect()
}

#[test]
fn streaming_labels_equal_a_whole_map_label_on_a_three_by_three_fixture() {
    let settings = coarse();
    for joined in [false, true] {
        let files = grid(&settings, joined);
        assert!(files.len() >= 5, "the fixture bakes {} ADTs", files.len());
        let table = label(&settings, &files).unwrap();
        let expected = whole_map(&settings, &files);
        assert_eq!(islands_of(&table, &files), expected, "joined {joined}");
        let wanted = if joined { 3 } else { 4 };
        assert_eq!(table.count(), wanted, "joined {joined}");
    }
}

#[test]
fn the_order_of_the_input_list_does_not_change_the_labels() {
    let settings = coarse();
    let files = grid(&settings, false);
    let (source, mut list) = staged(&files);
    let forward = label_islands(MAP, &settings, &list, &source).unwrap();
    list.reverse();
    let backward = label_islands(MAP, &settings, &list, &source).unwrap();
    assert_eq!(forward, backward);
}

#[test]
fn two_encodes_of_one_table_are_identical_and_survive_a_second_label() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let first = label(&settings, &files).unwrap();
    let second = label(&settings, &files).unwrap();
    let hash = settings.settings_hash();
    let bytes = first.encode(MAP, hash);
    assert_eq!(bytes, first.encode(MAP, hash));
    assert_eq!(bytes, second.encode(MAP, hash));
    assert_ne!(bytes, first.encode(MAP + 1, hash));
    assert_ne!(bytes, first.encode(MAP, hash + 1));
}

#[test]
fn a_wisl_file_round_trips_through_decode_and_encode() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let table = label(&settings, &files).unwrap();
    let hash = settings.settings_hash();
    let bytes = table.encode(MAP, hash);
    assert_eq!(&bytes[..4], b"WISL");
    let decoded = IslandTable::decode(&bytes, MAP, hash).unwrap();
    assert_eq!(decoded.count(), table.count());
    assert_eq!(decoded.encode(MAP, hash), bytes);
    assert!(matches!(
        IslandTable::decode(&bytes, MAP + 1, hash),
        Err(NavError::WrongMap)
    ));
    assert!(matches!(
        IslandTable::decode(&bytes, MAP, hash + 1),
        Err(NavError::SettingsMismatch)
    ));
}

#[test]
fn an_empty_table_encodes_to_a_header_that_decodes() {
    let settings = testkit::settings(1);
    let table = label_islands(MAP, &settings, &[], &Files(BTreeMap::new())).unwrap();
    assert_eq!(table.count(), 0);
    let bytes = table.encode(MAP, 5);
    assert_eq!(bytes.len(), 32);
    assert_eq!(IslandTable::decode(&bytes, MAP, 5).unwrap(), table);
}

/// The index of `files` with just the fields `world_spec` reads.
fn index_of(settings: &NavSettings, files: &[(AdtKey, Vec<u8>)], islands: &[u8]) -> NavIndex {
    let adts = files
        .iter()
        .map(|(adt, bytes)| {
            let parsed = parse_wnav(bytes).unwrap();
            AdtEntry {
                ax: adt.ax,
                ay: adt.ay,
                input_hash: Some([0; 16]),
                status: AdtStatus::Baked(BakedAdt {
                    file: "t/file.wnav".to_string(),
                    bytes: bytes.len() as u64,
                    sha256: sha256(bytes),
                    polys: parsed.header.polys,
                    subtiles: parsed
                        .records
                        .iter()
                        .map(|record| IndexSubtile {
                            sc: record.sc,
                            sr: record.sr,
                            z_min: record.z_min,
                            z_max: record.z_max,
                            polys: record.poly_count,
                        })
                        .collect(),
                    links: Vec::new(),
                }),
            }
        })
        .collect();
    NavIndex {
        map_id: MAP,
        generation: Generation(1),
        settings_hash: settings.settings_hash(),
        settings: *settings,
        z_min: -1.0,
        z_max: 1.0,
        islands: IslandsRef {
            file: "islands.wisl".to_string(),
            bytes: islands.len() as u64,
            sha256: sha256(islands),
            count: 0,
        },
        whpa: None,
        adts,
        links: Vec::new(),
        bake_trace_id: "0".repeat(32),
    }
}

#[test]
fn a_labelled_table_survives_encode_decode_and_world_spec_with_real_sub_tile_positions() {
    let settings = NavSettings {
        indoor_bits: true,
        ..testkit::settings(1)
    };
    assert_eq!(settings, NavSettings::product(4).unwrap());
    let indoor = testkit::HalfIndoor::new(f32::NEG_INFINITY);
    let scene = testkit::floor_scene(testkit::adt(), &[(1, 0), (3, 2)], &settings);
    let files = testkit::scene_files(MAP, &scene, &[testkit::adt()], &settings, Some(&indoor));
    let table = label(&settings, &files).unwrap();
    assert_eq!(table.count(), 2);

    let bytes = table.encode(MAP, settings.settings_hash());
    let index = index_of(&settings, &files, &bytes);
    let spec = index.world_spec(&bytes).unwrap();
    assert_eq!(spec.islands.count(), table.count());
    assert_eq!(spec.islands, table);
    for (adt, file) in &files {
        for record in parse_wnav(file).unwrap().records {
            let sub = SubtileKey {
                adt: *adt,
                sc: record.sc,
                sr: record.sr,
            };
            for poly in 0..record.poly_count {
                assert_eq!(spec.islands.island(sub, poly), table.island(sub, poly));
            }
        }
    }
    let wrong_place = SubtileKey {
        adt: testkit::adt(),
        sc: 0,
        sr: 3,
    };
    assert_eq!(spec.islands.island(wrong_place, 0), None);
    NavWorld::new(spec).unwrap();
}

#[test]
fn a_world_refuses_a_labelled_table_whose_record_names_another_sha256() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let table = label(&settings, &files).unwrap();
    let (adt, bytes) = &files[0];
    let spec = |sha: [u8; 32]| WorldSpec {
        map_id: MAP,
        settings,
        generation: Generation(0),
        z_min: -10.0,
        z_max: 10.0,
        baked: vec![BakedAdtSpec {
            adt: *adt,
            sha256: sha,
            subtiles: parse_wnav(bytes)
                .unwrap()
                .records
                .iter()
                .map(|record| (record.sc, record.sr))
                .collect(),
        }],
        islands: table.clone(),
    };
    assert!(NavWorld::new(spec(sha256(bytes))).is_ok());
    let mut other = sha256(bytes);
    other[0] ^= 1;
    assert!(matches!(
        NavWorld::new(spec(other)),
        Err(NavError::BadLayout("islands"))
    ));
}

#[test]
fn a_file_that_differs_from_the_named_hash_is_refused() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let (source, mut list) = staged(&files);
    list[0].1[0] ^= 1;
    let refused = label_islands(MAP, &settings, &list, &source).unwrap_err();
    assert!(matches!(refused, NavError::HashMismatch { adt } if adt == files[0].0));

    // A file that is also unparseable is refused for its hash first.
    let (_, list) = staged(&files);
    let (damaged, _) = staged(&[(files[0].0, vec![0u8; 3])]);
    let refused = label_islands(MAP, &settings, &list[..1], &damaged).unwrap_err();
    assert!(matches!(refused, NavError::HashMismatch { adt } if adt == files[0].0));
}

#[test]
fn a_duplicate_adt_and_a_missing_file_are_refused() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let (source, list) = staged(&files);
    let twice = [list[0], list[0]];
    assert!(matches!(
        label_islands(MAP, &settings, &twice, &source),
        Err(NavError::InvalidArgument("duplicate ADT"))
    ));
    let empty = Files(BTreeMap::new());
    assert!(matches!(
        label_islands(MAP, &settings, &list, &empty),
        Err(NavError::NotKnown(_))
    ));
}

#[test]
fn files_of_another_map_or_other_settings_are_refused() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let (source, list) = staged(&files);
    assert!(matches!(
        label_islands(MAP + 1, &settings, &list, &source),
        Err(NavError::WrongMap)
    ));
    let other = testkit::settings(2);
    assert!(matches!(
        label_islands(MAP, &other, &list, &source),
        Err(NavError::SettingsMismatch)
    ));
    let broken = NavSettings {
        subtiles_per_adt: 5,
        ..settings
    };
    assert!(matches!(
        label_islands(MAP, &broken, &list, &source),
        Err(NavError::InvalidSettings(_))
    ));
}

#[test]
fn a_file_under_the_wrong_adt_key_is_refused() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let other = AdtKey { ax: 33, ay: 32 };
    let bytes = files[0].1.clone();
    let list = [(other, sha256(&bytes))];
    let source = Files(BTreeMap::from([(other, bytes)]));
    let outcome = label_islands(MAP, &settings, &list, &source);
    assert!(matches!(outcome, Err(NavError::WrongAdt)), "{outcome:?}");
}

#[test]
fn damaged_files_with_a_matching_hash_never_panic() {
    let settings = testkit::settings(1);
    let files = two_platforms(&settings, false);
    let original = &files[0].1;
    let adt = files[0].0;
    let step = original.len() / 40 + 1;
    for at in (0..original.len()).step_by(step) {
        let mut damaged = original.clone();
        damaged[at] ^= 0xff;
        let list = [(adt, sha256(&damaged))];
        let source = Files(BTreeMap::from([(adt, damaged)]));
        let _ = label_islands(MAP, &settings, &list, &source);
        let mut cut = original.clone();
        cut.truncate(at);
        let list = [(adt, sha256(&cut))];
        let source = Files(BTreeMap::from([(adt, cut)]));
        assert!(label_islands(MAP, &settings, &list, &source).is_err());
    }
}

#[test]
fn a_table_of_several_adts_encodes_to_a_file_that_decodes_to_the_same_bytes() {
    let settings = coarse();
    let files = grid(&settings, true);
    let table = label(&settings, &files).unwrap();
    let hash = settings.settings_hash();
    let bytes = table.encode(MAP, hash);
    let decoded = IslandTable::decode(&bytes, MAP, hash).unwrap();
    assert_eq!(decoded.count(), table.count());
    assert_eq!(decoded.encode(MAP, hash), bytes);
    for (adt, file) in &files {
        assert_eq!(decoded.sha256_of(*adt), Some(sha256(file)));
    }
}

#[test]
fn a_sub_tile_too_large_for_the_wisl_fields_is_refused() {
    use crate::islands::{IslandAdt, IslandSubtile};
    let record = |poly_count: u32, runs: Vec<(u32, u32)>| IslandAdt {
        adt: testkit::adt(),
        sha256: [1; 32],
        subtiles: vec![IslandSubtile {
            sc: 0,
            sr: 0,
            poly_count,
            runs,
        }],
    };
    let too_many_polygons = record(70_000, vec![(0, 70_000)]);
    assert!(matches!(
        IslandTable::from_runs(1, vec![too_many_polygons]),
        Err(NavError::BadLayout("islands sub-tile size"))
    ));
    let too_many_runs = record(0, vec![(0, 0); 70_000]);
    assert!(matches!(
        IslandTable::from_runs(1, vec![too_many_runs]),
        Err(NavError::BadLayout("islands sub-tile size"))
    ));
    assert!(IslandTable::from_runs(1, vec![record(65_535, vec![(0, 65_535)])]).is_ok());
}
