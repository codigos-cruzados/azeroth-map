//! Unit tests for the XY snap procedure (U14, part 04 section 5.2) over a fake column backend.

use navmesh::WorldPoint;
use router::oracle::{OracleError, SnapInput, SnapResult, SnapRule};
use router::snap::{
    BackendColumn, SNAP_MAX_LEVELS, SNAP_MIN_HALF_YD, SNAP_NARROW_HALF_YD, SNAP_NEAREST_SEARCH_YD,
    SnapBackend, snap_point,
};

#[derive(Clone, Debug)]
struct FakeLevel {
    point: WorldPoint,
    moved_yd: f32,
    escapes: bool,
}

impl FakeLevel {
    fn new(x: f32, y: f32, z: f32, moved_yd: f32, escapes: bool) -> Self {
        Self {
            point: WorldPoint { x, y, z },
            moved_yd,
            escapes,
        }
    }
}

struct FakeColumnBackend {
    responses: Vec<(f32, BackendColumn<FakeLevel>)>,
    queried_extents: Vec<f32>,
}

impl FakeColumnBackend {
    fn new(responses: Vec<(f32, BackendColumn<FakeLevel>)>) -> Self {
        Self {
            responses,
            queried_extents: Vec::new(),
        }
    }
}

impl SnapBackend for FakeColumnBackend {
    type Level = FakeLevel;

    fn column(
        &mut self,
        _map_id: u32,
        _x: f64,
        _y: f64,
        half_extent_yd: f32,
    ) -> Result<BackendColumn<Self::Level>, OracleError> {
        self.queried_extents.push(half_extent_yd);
        for (expected_extent, col) in &self.responses {
            if (*expected_extent - half_extent_yd).abs() < 1e-4 {
                return Ok(col.clone());
            }
        }
        Ok(BackendColumn {
            levels: Vec::new(),
            empty: true,
            truncated: false,
            tiles_missing: false,
        })
    }

    fn escapes(&mut self, level: &Self::Level) -> Result<bool, OracleError> {
        Ok(level.escapes)
    }

    fn point(&self, level: &Self::Level) -> WorldPoint {
        level.point
    }

    fn moved_yd(&self, level: &Self::Level) -> f32 {
        level.moved_yd
    }
}

fn input_xy(x: f64, y: f64, z: Option<f32>, radius_yd: f32, rule: SnapRule) -> SnapInput {
    SnapInput {
        map_id: 0,
        x,
        y,
        z,
        radius_yd,
        rule,
    }
}

#[test]
fn u14_narrow_queried_before_wide_and_stops_when_narrow_succeeds() {
    let level = FakeLevel::new(10.0, 20.0, 5.0, 0.2, true);
    let mut backend = FakeColumnBackend::new(vec![
        (
            SNAP_NARROW_HALF_YD,
            BackendColumn {
                levels: vec![level],
                empty: false,
                truncated: false,
                tiles_missing: false,
            },
        ),
        (
            40.0,
            BackendColumn {
                levels: vec![FakeLevel::new(15.0, 20.0, 5.0, 5.0, true)],
                empty: false,
                truncated: false,
                tiles_missing: false,
            },
        ),
    ]);

    let (result, chosen) = snap_point(
        &mut backend,
        &input_xy(10.0, 20.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("snap should succeed");

    assert_eq!(backend.queried_extents, vec![SNAP_NARROW_HALF_YD]);
    assert!(chosen.is_some());
    match result {
        SnapResult::Snapped {
            at,
            moved_yd,
            level_guessed,
            alternatives,
            tiles_missing,
        } => {
            assert_eq!(
                at.point,
                WorldPoint {
                    x: 10.0,
                    y: 20.0,
                    z: 5.0
                }
            );
            assert!((moved_yd - 0.2).abs() < 1e-5);
            assert!(!level_guessed);
            assert!(alternatives.is_empty());
            assert!(!tiles_missing);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }
}

#[test]
fn u14_truncated_40yd_then_complete_20yd_uses_20yd_result() {
    let mut backend = FakeColumnBackend::new(vec![
        (
            40.0,
            BackendColumn {
                levels: vec![FakeLevel::new(30.0, 0.0, 1.0, 30.0, true)],
                empty: false,
                truncated: true,
                tiles_missing: false,
            },
        ),
        (
            20.0,
            BackendColumn {
                levels: vec![FakeLevel::new(12.0, 0.0, 2.0, 12.0, true)],
                empty: false,
                truncated: false,
                tiles_missing: false,
            },
        ),
    ]);

    let (result, _) = snap_point(
        &mut backend,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("snap should succeed");

    assert_eq!(
        backend.queried_extents,
        vec![SNAP_NARROW_HALF_YD, 40.0, 20.0]
    );
    match result {
        SnapResult::Snapped {
            at, level_guessed, ..
        } => {
            assert_eq!(
                at.point,
                WorldPoint {
                    x: 12.0,
                    y: 0.0,
                    z: 2.0
                }
            );
            assert!(!level_guessed);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }
}

#[test]
fn u14_truncated_then_empty_uses_smallest_truncated_and_marks_level_guessed() {
    let mut backend = FakeColumnBackend::new(vec![
        (
            40.0,
            BackendColumn {
                levels: vec![FakeLevel::new(25.0, 0.0, 4.0, 25.0, true)],
                empty: false,
                truncated: true,
                tiles_missing: false,
            },
        ),
        (
            20.0,
            BackendColumn {
                levels: Vec::new(),
                empty: true,
                truncated: false,
                tiles_missing: false,
            },
        ),
    ]);

    let (result, _) = snap_point(
        &mut backend,
        &input_xy(0.0, 0.0, Some(4.0), 40.0, SnapRule::UserStop),
    )
    .expect("snap should succeed");

    assert_eq!(
        backend.queried_extents,
        vec![SNAP_NARROW_HALF_YD, 40.0, 20.0]
    );
    match result {
        SnapResult::Snapped {
            at, level_guessed, ..
        } => {
            assert_eq!(
                at.point,
                WorldPoint {
                    x: 25.0,
                    y: 0.0,
                    z: 4.0
                }
            );
            assert!(level_guessed);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }
}

#[test]
fn u14_truncated_down_to_min_half_marks_level_guessed() {
    let mut backend = FakeColumnBackend::new(vec![
        (
            SNAP_NARROW_HALF_YD,
            BackendColumn {
                levels: vec![FakeLevel::new(0.4, 0.0, 1.0, 0.4, true)],
                empty: false,
                truncated: true,
                tiles_missing: false,
            },
        ),
        (
            SNAP_MIN_HALF_YD,
            BackendColumn {
                levels: vec![FakeLevel::new(0.2, 0.0, 3.0, 0.2, true)],
                empty: false,
                truncated: true,
                tiles_missing: true,
            },
        ),
    ]);

    let (result, _) = snap_point(
        &mut backend,
        &input_xy(0.0, 0.0, Some(3.0), 40.0, SnapRule::UserStop),
    )
    .expect("snap should succeed");

    assert_eq!(
        backend.queried_extents,
        vec![SNAP_NARROW_HALF_YD, SNAP_MIN_HALF_YD]
    );
    match result {
        SnapResult::Snapped {
            at,
            level_guessed,
            tiles_missing,
            ..
        } => {
            assert_eq!(
                at.point,
                WorldPoint {
                    x: 0.2,
                    y: 0.0,
                    z: 3.0
                }
            );
            assert!(level_guessed);
            assert!(tiles_missing);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }
}

#[test]
fn u14_level_selection_highest_for_user_stop_lowest_for_bind_nearest_3d_with_z() {
    let levels = vec![
        FakeLevel::new(0.0, 0.0, 0.0, 0.1, true),
        FakeLevel::new(0.0, 0.0, 6.0, 0.1, true),
        FakeLevel::new(0.0, 0.0, 12.0, 0.1, true),
    ];
    let col = BackendColumn {
        levels,
        empty: false,
        truncated: false,
        tiles_missing: false,
    };

    // UserStop without z -> highest (z = 12), level_guessed = true, alternatives highest first.
    let mut b_user = FakeColumnBackend::new(vec![(SNAP_NARROW_HALF_YD, col.clone())]);
    let (res_user, _) = snap_point(
        &mut b_user,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("user stop snap");
    match res_user {
        SnapResult::Snapped {
            at,
            level_guessed,
            alternatives,
            ..
        } => {
            assert!((at.point.z - 12.0).abs() < 1e-5);
            assert!(level_guessed);
            assert_eq!(alternatives.len(), 2);
            assert!((alternatives[0].z - 6.0).abs() < 1e-5);
            assert!((alternatives[1].z - 0.0).abs() < 1e-5);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }

    // Bind without z -> lowest (z = 0), level_guessed = true.
    let mut b_bind = FakeColumnBackend::new(vec![(SNAP_NARROW_HALF_YD, col.clone())]);
    let (res_bind, _) = snap_point(&mut b_bind, &input_xy(0.0, 0.0, None, 40.0, SnapRule::Bind))
        .expect("bind snap");
    match res_bind {
        SnapResult::Snapped {
            at,
            level_guessed,
            alternatives,
            ..
        } => {
            assert!((at.point.z - 0.0).abs() < 1e-5);
            assert!(level_guessed);
            assert_eq!(alternatives.len(), 2);
            assert!((alternatives[0].z - 12.0).abs() < 1e-5);
            assert!((alternatives[1].z - 6.0).abs() < 1e-5);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }

    // With z = 5.5 -> nearest 3D (z = 6.0), level_guessed = false.
    let mut b_z = FakeColumnBackend::new(vec![(SNAP_NARROW_HALF_YD, col)]);
    let (res_z, _) = snap_point(
        &mut b_z,
        &input_xy(0.0, 0.0, Some(5.5), 40.0, SnapRule::UserStop),
    )
    .expect("z snap");
    match res_z {
        SnapResult::Snapped {
            at, level_guessed, ..
        } => {
            assert!((at.point.z - 6.0).abs() < 1e-5);
            assert!(!level_guessed);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }
}

#[test]
fn u14_closed_levels_dropped_unless_all_are_closed() {
    // Mixed: roof (z=20, closed) is dropped in favour of ground (z=0, escapes).
    let mut b_mixed = FakeColumnBackend::new(vec![(
        SNAP_NARROW_HALF_YD,
        BackendColumn {
            levels: vec![
                FakeLevel::new(0.0, 0.0, 20.0, 0.1, false),
                FakeLevel::new(0.0, 0.0, 0.0, 0.1, true),
            ],
            empty: false,
            truncated: false,
            tiles_missing: false,
        },
    )]);
    let (res_mixed, _) = snap_point(
        &mut b_mixed,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("mixed escape snap");
    match res_mixed {
        SnapResult::Snapped {
            at,
            level_guessed,
            alternatives,
            ..
        } => {
            assert!((at.point.z - 0.0).abs() < 1e-5);
            assert!(!level_guessed);
            assert!(alternatives.is_empty());
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }

    // All closed: keep them all, so highest (z=20) is chosen and z=0 is an alternative.
    let mut b_all_closed = FakeColumnBackend::new(vec![(
        SNAP_NARROW_HALF_YD,
        BackendColumn {
            levels: vec![
                FakeLevel::new(0.0, 0.0, 20.0, 0.1, false),
                FakeLevel::new(0.0, 0.0, 0.0, 0.1, false),
            ],
            empty: false,
            truncated: false,
            tiles_missing: false,
        },
    )]);
    let (res_all, _) = snap_point(
        &mut b_all_closed,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("all closed snap");
    match res_all {
        SnapResult::Snapped {
            at,
            level_guessed,
            alternatives,
            ..
        } => {
            assert!((at.point.z - 20.0).abs() < 1e-5);
            assert!(level_guessed);
            assert_eq!(alternatives.len(), 1);
            assert!((alternatives[0].z - 0.0).abs() < 1e-5);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }
}

#[test]
fn u14_caps_levels_to_snap_max_levels_and_reports_too_far_nearest() {
    // 6 levels -> capped to SNAP_MAX_LEVELS (4), so alternatives has at most 3.
    let levels = vec![
        FakeLevel::new(0.0, 0.0, 1.0, 0.1, true),
        FakeLevel::new(0.0, 0.0, 5.0, 0.1, true),
        FakeLevel::new(0.0, 0.0, 9.0, 0.2, true),
        FakeLevel::new(0.0, 0.0, 13.0, 0.2, true),
        FakeLevel::new(0.0, 0.0, 17.0, 0.3, true),
        FakeLevel::new(0.0, 0.0, 21.0, 0.4, true),
    ];
    let mut backend = FakeColumnBackend::new(vec![(
        SNAP_NARROW_HALF_YD,
        BackendColumn {
            levels,
            empty: false,
            truncated: false,
            tiles_missing: false,
        },
    )]);
    let (res, _) = snap_point(
        &mut backend,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("capped snap");
    match res {
        SnapResult::Snapped { alternatives, .. } => {
            assert_eq!(alternatives.len(), SNAP_MAX_LEVELS - 1);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped"),
    }

    // Empty within 40 yd, candidate at 95 yd in 200 yd nearest search -> TooFar { nearest_yd: Some(95.0) }.
    let mut b_far = FakeColumnBackend::new(vec![(
        SNAP_NEAREST_SEARCH_YD,
        BackendColumn {
            levels: vec![
                FakeLevel::new(120.0, 0.0, 0.0, 120.0, true),
                FakeLevel::new(95.0, 0.0, 0.0, 95.0, true),
            ],
            empty: false,
            truncated: false,
            tiles_missing: true,
        },
    )]);
    let (res_far, chosen) = snap_point(
        &mut b_far,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("too far snap");
    assert!(chosen.is_none());
    assert_eq!(
        res_far,
        SnapResult::TooFar {
            nearest_yd: Some(95.0),
            tiles_missing: true,
        }
    );
}

#[test]
fn snap_rejects_non_finite_and_out_of_bounds_inputs() {
    let mut backend = FakeColumnBackend::new(Vec::new());
    let bad_inputs = [
        input_xy(f64::NAN, 0.0, None, 40.0, SnapRule::UserStop),
        input_xy(0.0, f64::INFINITY, None, 40.0, SnapRule::UserStop),
        input_xy(20_001.0, 0.0, None, 40.0, SnapRule::UserStop),
        input_xy(0.0, 0.0, Some(f32::NAN), 40.0, SnapRule::UserStop),
        input_xy(0.0, 0.0, None, 0.0, SnapRule::UserStop),
        input_xy(0.0, 0.0, None, -5.0, SnapRule::UserStop),
        input_xy(0.0, 0.0, None, f32::NAN, SnapRule::UserStop),
    ];
    for bad in bad_inputs {
        let err = snap_point(&mut backend, &bad).expect_err("invalid input must fail");
        assert!(matches!(err, OracleError::Adapter(_)));
    }
}

#[test]
fn snap_falls_back_to_wide_when_narrow_only_hits_distant_aabb() {
    // Narrow 0.5 yd query returns a polygon whose AABB overlapped the box, but its closest point
    // is 54 yd away (> radius_yd 40). Wide 40 yd query returns both a 54 yd level and a 28 yd level.
    let mut backend = FakeColumnBackend::new(vec![
        (
            SNAP_NARROW_HALF_YD,
            BackendColumn {
                levels: vec![FakeLevel::new(54.0, 0.0, 10.0, 54.0, true)],
                empty: false,
                truncated: false,
                tiles_missing: false,
            },
        ),
        (
            40.0,
            BackendColumn {
                levels: vec![
                    FakeLevel::new(54.0, 0.0, 10.0, 54.0, true),
                    FakeLevel::new(28.0, 0.0, 0.0, 28.0, true),
                ],
                empty: false,
                truncated: false,
                tiles_missing: false,
            },
        ),
    ]);
    let (res, chosen) = snap_point(
        &mut backend,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("snap should succeed on wide fallback");
    assert!(chosen.is_some());
    assert_eq!(backend.queried_extents, vec![SNAP_NARROW_HALF_YD, 40.0]);
    match res {
        SnapResult::Snapped {
            at,
            moved_yd,
            alternatives,
            ..
        } => {
            assert!((at.point.x - 28.0).abs() < 1e-4);
            assert!((moved_yd - 28.0).abs() < 1e-4);
            assert!(alternatives.is_empty());
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped on wide fallback"),
    }
}

#[test]
fn snap_widens_to_radius_when_narrow_only_hits_sealed_pocket() {
    // Narrow 0.5 yd query hits only a sealed pocket (e.g. counter/roof). Wide 40 yd query holds
    // both the sealed pocket, a closer escaping floor, and a higher escaping floor.
    let make_backend = || {
        FakeColumnBackend::new(vec![
            (
                SNAP_NARROW_HALF_YD,
                BackendColumn {
                    levels: vec![FakeLevel::new(0.0, 0.0, 8.0, 0.1, false)],
                    empty: false,
                    truncated: false,
                    tiles_missing: false,
                },
            ),
            (
                40.0,
                BackendColumn {
                    levels: vec![
                        FakeLevel::new(0.0, 0.0, 8.0, 0.1, false),
                        FakeLevel::new(6.0, 0.0, 2.0, 6.0, true),
                        FakeLevel::new(10.0, 0.0, 12.0, 10.0, true),
                        FakeLevel::new(50.0, 0.0, 20.0, 50.0, true),
                    ],
                    empty: false,
                    truncated: false,
                    tiles_missing: true,
                },
            ),
        ])
    };

    // UserStop picks highest escaping level within radius_yd (z = 12, ignores 50 yd outside radius).
    let mut b_user = make_backend();
    let (res_user, chosen_user) = snap_point(
        &mut b_user,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("user stop widens to escaping wide floor");
    assert!(chosen_user.is_some());
    assert_eq!(b_user.queried_extents, vec![SNAP_NARROW_HALF_YD, 40.0]);
    match res_user {
        SnapResult::Snapped {
            at,
            moved_yd,
            level_guessed,
            alternatives,
            tiles_missing,
        } => {
            assert!((at.point.z - 12.0).abs() < 1e-4);
            assert!((moved_yd - 10.0).abs() < 1e-4);
            assert!(level_guessed);
            assert!(tiles_missing);
            assert_eq!(alternatives.len(), 1);
            assert!((alternatives[0].z - 2.0).abs() < 1e-4);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped for UserStop"),
    }

    // Bind picks lowest escaping level within radius_yd (z = 2).
    let mut b_bind = make_backend();
    let (res_bind, chosen_bind) =
        snap_point(&mut b_bind, &input_xy(0.0, 0.0, None, 40.0, SnapRule::Bind))
            .expect("bind widens to escaping wide floor");
    assert!(chosen_bind.is_some());
    assert_eq!(b_bind.queried_extents, vec![SNAP_NARROW_HALF_YD, 40.0]);
    match res_bind {
        SnapResult::Snapped {
            at,
            moved_yd,
            level_guessed,
            alternatives,
            tiles_missing,
        } => {
            assert!((at.point.z - 2.0).abs() < 1e-4);
            assert!((moved_yd - 6.0).abs() < 1e-4);
            assert!(level_guessed);
            assert!(tiles_missing);
            assert_eq!(alternatives.len(), 1);
            assert!((alternatives[0].z - 12.0).abs() < 1e-4);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped for Bind"),
    }
}

#[test]
fn snap_keeps_sealed_narrow_pocket_when_wide_column_also_has_no_escaping_level() {
    let mut backend = FakeColumnBackend::new(vec![
        (
            SNAP_NARROW_HALF_YD,
            BackendColumn {
                levels: vec![FakeLevel::new(0.0, 0.0, 8.0, 0.1, false)],
                empty: false,
                truncated: false,
                tiles_missing: false,
            },
        ),
        (
            40.0,
            BackendColumn {
                levels: vec![
                    FakeLevel::new(0.0, 0.0, 8.0, 0.1, false),
                    FakeLevel::new(12.0, 0.0, 0.0, 12.0, false),
                ],
                empty: false,
                truncated: true,
                tiles_missing: true,
            },
        ),
    ]);
    let (res, chosen) = snap_point(
        &mut backend,
        &input_xy(0.0, 0.0, None, 40.0, SnapRule::UserStop),
    )
    .expect("sealed pocket kept when nothing escapes");
    assert!(chosen.is_some());
    assert_eq!(
        backend.queried_extents,
        vec![SNAP_NARROW_HALF_YD, 40.0, 20.0]
    );
    match res {
        SnapResult::Snapped {
            at,
            moved_yd,
            level_guessed,
            tiles_missing,
            ..
        } => {
            assert!((at.point.z - 8.0).abs() < 1e-4);
            assert!((moved_yd - 0.1).abs() < 1e-4);
            assert!(!level_guessed);
            assert!(tiles_missing);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped fallback to sealed narrow pocket"),
    }
}
