//! Conversion of planned [`SegmentRoute`] edges into materialized C5 [`Leg`]s: walk-run splitting,
//! short-run merging, chained-flight merging, transport geometry, densification, rounding and warnings.

use std::borrow::Cow;
use std::collections::BTreeSet;

use navmesh::{RegionRule, SurfaceArea, WorldPoint};
use routedata::curated::{Names as CuratedNames, RouteKind as CuratedRouteKind};

use crate::api::{
    FlightNode, Leg, LegGeometry, Names, PolylinePiece, RouteEnd, RouteHearthstone, RouteKind,
    RouteStop, TransportRef, Warning, WarningCode,
};
use crate::clock::{Clock, Deadline};
use crate::cost::CostModel;
use crate::danger::{DangerRegion, MaskCache, danger_profile, evaluate_leg_danger};
use crate::model::{LegMode, MapPoint, ResolvedOptions, ResolvedProfile};
use crate::oracle::{Corner, OracleError, OracleSet, WalkEdge};
use crate::search::{RouteEdge, SegmentRoute};

/// Runs shorter than this length in yards between two runs of the same other non-elevator mode merge
/// into the surrounding mode.
pub const LEG_MERGE_MIN_YD: f64 = 3.0;

/// Taxi-point flag bit indicating a piece break after that point.
const TAXI_POINT_SPLIT_FLAG: u32 = 0x1;

/// Shared inputs for [`build_legs`].
pub struct LegContext<'a> {
    /// Loaded route-data generation.
    pub data: &'a routedata::data::RouteData,
    /// Validated request profile.
    pub profile: &'a ResolvedProfile,
    /// Request cost model.
    pub cost: &'a CostModel,
    /// Resolved request options (uses `densify_yd`).
    pub options: &'a ResolvedOptions,
    /// Per-generation danger-mask cache.
    pub masks: &'a MaskCache,
    /// Injected monotonic clock.
    pub clock: &'a dyn Clock,
    /// Request planning deadline.
    pub deadline: Deadline,
    /// Snapped request stops (used as origin for `Hearth` legs).
    pub stops: &'a [RouteStop],
    /// Snapped hearthstone bind info, when applicable.
    pub hearthstone: Option<&'a RouteHearthstone>,
}

/// Result of [`build_legs`] for one segment.
#[derive(Clone, Debug, PartialEq)]
pub struct LegsOutcome {
    /// Materialized legs for the segment in travel order.
    pub legs: Vec<Leg>,
    /// True when at least one walk run fell back to corners only because densify tiles were missing.
    pub densify_tiles_missing: bool,
    /// Maps whose nav oracle was consulted while building the legs.
    pub maps_used: BTreeSet<u32>,
}

/// Rounds a value to 0.1, normalizing `-0.0` to `0.0`.
#[must_use]
pub(crate) fn round_1(value: f64) -> f64 {
    let rounded = (value * 10.0).round() / 10.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Rounds a value to 0.01, normalizing `-0.0` to `0.0`.
#[must_use]
pub(crate) fn round_2(value: f64) -> f64 {
    let rounded = (value * 100.0).round() / 100.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Rounds a [`WorldPoint`] into a [`MapPoint`] at 0.01 yd precision.
#[must_use]
pub(crate) fn map_point_from_world(map_id: u32, point: WorldPoint) -> MapPoint {
    MapPoint {
        map_id,
        x: round_2(f64::from(point.x)),
        y: round_2(f64::from(point.y)),
        z: round_2(f64::from(point.z)),
    }
}

/// Rounds raw `f64` coordinates into a [`MapPoint`] at 0.01 yd precision.
#[must_use]
fn map_point_rounded(map_id: u32, x: f64, y: f64, z: f64) -> MapPoint {
    MapPoint {
        map_id,
        x: round_2(x),
        y: round_2(y),
        z: round_2(z),
    }
}

/// Builds a [`Warning`] with only `code` populated and all optional fields set to `None`.
#[must_use]
pub(crate) fn blank_warning(code: WarningCode) -> Warning {
    Warning {
        code,
        from_index: None,
        to_index: None,
        area_id: None,
        area_name: None,
        zone_min_level: None,
        player_level: None,
        level_is_estimated: None,
        hub_faction: None,
        gap_ratio: None,
        map_id: None,
    }
}

/// Converts `routedata::curated::Names` into `api::Names`.
fn to_api_names(names: &CuratedNames) -> Names {
    Names {
        en: names.en.clone(),
        es: names.es.clone(),
    }
}

/// Converts `routedata::curated::RouteKind` into `api::RouteKind` and its [`LegMode`].
const fn map_route_kind(kind: CuratedRouteKind) -> (RouteKind, LegMode) {
    match kind {
        CuratedRouteKind::Boat => (RouteKind::Boat, LegMode::Boat),
        CuratedRouteKind::Zeppelin => (RouteKind::Zeppelin, LegMode::Zeppelin),
        CuratedRouteKind::Tram => (RouteKind::Tram, LegMode::Tram),
        CuratedRouteKind::Portal => (RouteKind::Portal, LegMode::Portal),
        CuratedRouteKind::Crossing => (RouteKind::Crossing, LegMode::Crossing),
    }
}

/// 3D Euclidean distance between two [`WorldPoint`]s.
fn world_distance_3d(a: WorldPoint, b: WorldPoint) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    let dz = f64::from(b.z) - f64::from(a.z);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// 3D Euclidean distance between two `[f64; 3]` points.
fn distance_3d_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Returns true when two [`WorldPoint`]s are bit-for-bit identical.
fn world_points_bit_eq(a: WorldPoint, b: WorldPoint) -> bool {
    a.x.to_bits() == b.x.to_bits()
        && a.y.to_bits() == b.y.to_bits()
        && a.z.to_bits() == b.z.to_bits()
}

/// Maps a corner's surface area and optional link id to its [`LegMode`].
const fn corner_mode(corner: &Corner) -> LegMode {
    if corner.link_id.is_some() {
        return LegMode::Elevator;
    }
    match corner.area {
        SurfaceArea::DeepWater | SurfaceArea::Fatigue => LegMode::Swim,
        SurfaceArea::Steep => LegMode::Steep,
        SurfaceArea::Ground
        | SurfaceArea::ShallowWater
        | SurfaceArea::Impassable
        | SurfaceArea::Elevator
        | SurfaceArea::Hazard => LegMode::Walk,
    }
}

/// Splits a densified point list into one slice per corner-to-corner segment using exact bit equality.
fn split_densified_by_corners(
    corners: &[Corner],
    densified: &[WorldPoint],
) -> Option<Vec<Vec<WorldPoint>>> {
    if corners.len() < 2 || densified.len() < corners.len() {
        return None;
    }
    let mut corner_indices = Vec::with_capacity(corners.len());
    let mut search_from = 0_usize;
    for corner in corners {
        let rel = densified[search_from..]
            .iter()
            .position(|pt| world_points_bit_eq(*pt, corner.point))?;
        let idx = search_from + rel;
        corner_indices.push(idx);
        search_from = idx + 1;
    }
    let mut segments = Vec::with_capacity(corners.len() - 1);
    for pair in corner_indices.windows(2) {
        segments.push(densified[pair[0]..=pair[1]].to_vec());
    }
    Some(segments)
}

/// One intermediate run inside a walk edge before conversion to [`Leg`].
struct WalkRun {
    mode: LegMode,
    link_id: Option<u32>,
    points: Vec<WorldPoint>,
    duration_s: f64,
    distance_yd: f64,
    is_estimated: bool,
}

/// Appends `more` onto `target`, skipping the first point when it duplicates the last point of `target`.
fn append_points(target: &mut Vec<WorldPoint>, more: &[WorldPoint]) {
    let start = usize::from(
        target
            .last()
            .zip(more.first())
            .is_some_and(|(last, first)| world_points_bit_eq(*last, *first)),
    );
    target.extend_from_slice(&more[start..]);
}

/// Builds per-run [`Leg`]s from a single [`RouteEdge::Walk`].
#[allow(
    clippy::too_many_lines,
    reason = "cohesive walk-edge pipeline: densify, corner durations, run merge, cumulative rounding and warnings"
)]
fn build_walk_legs(
    segment: u32,
    map_id: u32,
    edge: &WalkEdge,
    ctx: &LegContext<'_>,
    oracles: &mut dyn OracleSet,
    maps_used: &mut BTreeSet<u32>,
) -> Result<(Vec<Leg>, bool), OracleError> {
    if edge.corners.len() < 2 {
        return Ok((Vec::new(), false));
    }

    let edge: Cow<'_, WalkEdge> = if let Some(oracle) = oracles.oracle(map_id) {
        if oracle.is_unrefined(edge) {
            if ctx.deadline.passed(ctx.clock) {
                return Err(OracleError::DeadlinePassed);
            }
            maps_used.insert(map_id);
            let dp = danger_profile(ctx.profile);
            let mask = ctx.masks.mask(ctx.data, map_id, &dp);
            let blocked = mask.as_ref().map(|m| DangerRegion::blocked(m.clone()));
            let penalty = mask.map(DangerRegion::penalty);
            let blocked_ref = blocked.as_ref().map(|r| r as &dyn RegionRule);
            let penalty_ref = penalty.as_ref().map(|r| r as &dyn RegionRule);
            Cow::Owned(oracle.refine_walk(
                edge,
                ctx.cost.cost_profile(),
                blocked_ref,
                penalty_ref,
            )?)
        } else {
            Cow::Borrowed(edge)
        }
    } else {
        Cow::Borrowed(edge)
    };
    let edge = edge.as_ref();
    if edge.corners.len() < 2 {
        return Ok((Vec::new(), false));
    }

    let mut densify_tiles_missing = false;
    let densified_segments: Option<Vec<Vec<WorldPoint>>> = if ctx.options.densify_yd > 0.0 {
        if ctx.deadline.passed(ctx.clock) {
            return Err(OracleError::DeadlinePassed);
        }
        if let Some(oracle) = oracles.oracle(map_id) {
            maps_used.insert(map_id);
            #[allow(
                clippy::cast_possible_truncation,
                reason = "densify_yd is in [2, 50] and fits in f32"
            )]
            let step_yd = ctx.options.densify_yd as f32;
            let pts = oracle.densify(edge, step_yd)?;
            if let Some(split) = split_densified_by_corners(&edge.corners, &pts) {
                Some(split)
            } else {
                densify_tiles_missing = true;
                None
            }
        } else {
            densify_tiles_missing = true;
            None
        }
    } else {
        None
    };

    let seg_count = edge.corners.len() - 1;
    let seg_cost = ctx.cost.walk_segment_durations(&edge.corners);
    let mut seg_distances = Vec::with_capacity(seg_count);
    let mut seg_modes = Vec::with_capacity(seg_count);

    for pair in edge.corners.windows(2) {
        let from = &pair[0];
        let to = &pair[1];
        seg_modes.push(corner_mode(from));
        seg_distances.push(world_distance_3d(from.point, to.point));
    }

    // Group consecutive segments into runs of one mode (elevators never merge).
    let mut runs: Vec<WalkRun> = Vec::new();
    for i in 0..seg_count {
        let mode = seg_modes[i];
        let link_id = edge.corners[i].link_id;
        let (seg_duration_s, seg_is_estimated) = seg_cost[i];
        let pts: Vec<WorldPoint> = if mode == LegMode::Elevator {
            vec![edge.corners[i].point, edge.corners[i + 1].point]
        } else if let Some(ref segs) = densified_segments {
            segs[i].clone()
        } else {
            vec![edge.corners[i].point, edge.corners[i + 1].point]
        };

        let can_extend =
            mode != LegMode::Elevator && runs.last().is_some_and(|prev| prev.mode == mode);
        if can_extend {
            if let Some(prev) = runs.last_mut() {
                append_points(&mut prev.points, &pts);
                prev.duration_s += seg_duration_s;
                prev.distance_yd += seg_distances[i];
                prev.is_estimated |= seg_is_estimated;
            }
        } else {
            runs.push(WalkRun {
                mode,
                link_id,
                points: pts,
                duration_s: seg_duration_s,
                distance_yd: seg_distances[i],
                is_estimated: seg_is_estimated,
            });
        }
    }

    // Merge short runs (< LEG_MERGE_MIN_YD) sandwiched between two runs of the same other mode.
    let mut idx = 1_usize;
    while idx + 1 < runs.len() {
        let is_mergeable = runs[idx].mode != LegMode::Elevator
            && runs[idx].distance_yd < LEG_MERGE_MIN_YD
            && runs[idx - 1].mode == runs[idx + 1].mode
            && runs[idx - 1].mode != LegMode::Elevator
            && runs[idx - 1].mode != runs[idx].mode;
        if is_mergeable {
            let right = runs.remove(idx + 1);
            let mid = runs.remove(idx);
            let left = &mut runs[idx - 1];
            append_points(&mut left.points, &mid.points);
            append_points(&mut left.points, &right.points);
            left.duration_s += mid.duration_s + right.duration_s;
            left.distance_yd += mid.distance_yd + right.distance_yd;
            left.is_estimated |= mid.is_estimated || right.is_estimated;
            if idx > 1 {
                idx -= 1;
            }
        } else {
            idx += 1;
        }
    }

    // Cumulative rounding preserves the edge's total duration within 0.05 s and distance within 0.05 yd.
    let mut cum_dur = 0.0_f64;
    let mut rounded_cum_dur = 0.0_f64;
    let mut cum_dist = 0.0_f64;
    let mut rounded_cum_dist = 0.0_f64;

    let dp = danger_profile(ctx.profile);
    let mut legs = Vec::with_capacity(runs.len());

    for run in runs {
        cum_dur += run.duration_s;
        let next_dur = round_1(cum_dur);
        let leg_dur = round_1((next_dur - rounded_cum_dur).max(0.0));
        rounded_cum_dur = next_dur;

        cum_dist += run.distance_yd;
        let next_dist = round_1(cum_dist);
        let leg_dist = round_1((next_dist - rounded_cum_dist).max(0.0));
        rounded_cum_dist = next_dist;

        let first_pt = run.points[0];
        let last_pt = run.points[run.points.len() - 1];
        let mut coords = Vec::with_capacity(run.points.len() * 3);
        for pt in &run.points {
            coords.push(round_2(f64::from(pt.x)));
            coords.push(round_2(f64::from(pt.y)));
            coords.push(round_2(f64::from(pt.z)));
        }

        let transport = if run.mode == LegMode::Elevator {
            let link_id = run.link_id.unwrap_or(0);
            let names = ctx.data.elevator(link_id).map_or_else(
                || Names {
                    en: String::new(),
                    es: String::new(),
                },
                |el| to_api_names(&el.names),
            );
            Some(TransportRef::Elevator { link_id, names })
        } else {
            None
        };

        let mut leg = Leg {
            mode: run.mode,
            segment,
            from: map_point_from_world(map_id, first_pt),
            to: map_point_from_world(map_id, last_pt),
            geometry: LegGeometry::Path,
            polyline3d: vec![PolylinePiece { map_id, coords }],
            duration_sec: leg_dur,
            distance_yd: leg_dist,
            fare_copper: 0,
            is_estimated: run.is_estimated,
            transport,
            warnings: Vec::new(),
        };

        let (mut warnings, _, _) = evaluate_leg_danger(ctx.data, ctx.masks, &dp, &leg);
        if let Some(gap_ratio) = edge.approximate {
            let mut w = blank_warning(WarningCode::ApproximateLongRoute);
            w.gap_ratio = Some(round_1(f64::from(gap_ratio)));
            warnings.push(w);
        }
        if edge.tiles_missing || (densify_tiles_missing && run.mode != LegMode::Elevator) {
            warnings.push(blank_warning(WarningCode::TilesMissing));
        }
        leg.warnings = warnings;
        legs.push(leg);
    }

    Ok((legs, densify_tiles_missing))
}

/// Builds a single merged [`Leg`] for one or more consecutive [`RouteEdge::Flight`] edges.
#[allow(
    clippy::too_many_lines,
    reason = "single flight-chain builder combining nodes, piece splits, distance and transfer times"
)]
fn build_flight_leg(
    segment: u32,
    path_ids: &[u32],
    has_next_edge: bool,
    ctx: &LegContext<'_>,
) -> Option<Leg> {
    let snapshot = ctx.data.snapshot();
    let constants = &snapshot.constants;

    let mut duration_s = constants.board_s.value;
    let mut is_estimated = constants.board_s.is_estimated;
    if has_next_edge {
        duration_s += constants.alight_s.value;
        is_estimated |= constants.alight_s.is_estimated;
    }
    if path_ids.len() > 1 {
        #[allow(clippy::cast_precision_loss, reason = "flight chain length is tiny")]
        let connects = (path_ids.len() - 1) as f64;
        duration_s += connects * constants.flight_connect_s.value;
        is_estimated |= constants.flight_connect_s.is_estimated;
    }

    let mut fare_copper = 0_u64;
    let mut nodes: Vec<FlightNode> = Vec::new();
    let mut pieces: Vec<PolylinePiece> = Vec::new();
    let mut current_map: Option<u32> = None;
    let mut current_coords: Vec<f64> = Vec::new();
    let mut raw_pieces: Vec<Vec<[f64; 3]>> = Vec::new();
    let mut current_raw: Vec<[f64; 3]> = Vec::new();

    for &path_id in path_ids {
        let path = snapshot.taxi_paths.iter().find(|p| p.id == path_id)?;
        duration_s += path.length_yd / constants.flight_speed_yd_s.value + path.stop_delay_s;
        fare_copper = fare_copper.saturating_add(path.cost_copper);
        is_estimated |= constants.flight_speed_yd_s.is_estimated || path.delay_is_estimated;

        let push_node = |list: &mut Vec<FlightNode>, node_id: u32| {
            if list.last().is_some_and(|n| n.id == node_id) {
                return;
            }
            let name = ctx
                .data
                .taxi_node(node_id)
                .map_or_else(|| format!("Node {node_id}"), |n| n.name.clone());
            list.push(FlightNode { id: node_id, name });
        };
        push_node(&mut nodes, path.from);
        push_node(&mut nodes, path.to);

        for pt in &path.points {
            let map_changed = current_map.is_some_and(|m| m != pt.map_id);
            if map_changed && !current_coords.is_empty() {
                if let Some(m) = current_map.take() {
                    pieces.push(PolylinePiece {
                        map_id: m,
                        coords: std::mem::take(&mut current_coords),
                    });
                    raw_pieces.push(std::mem::take(&mut current_raw));
                }
            }
            current_map = Some(pt.map_id);
            let raw = [pt.x, pt.y, pt.z];
            let is_dup = current_raw.last().is_some_and(|last| {
                last[0].to_bits() == raw[0].to_bits()
                    && last[1].to_bits() == raw[1].to_bits()
                    && last[2].to_bits() == raw[2].to_bits()
            });
            if !is_dup {
                current_coords.push(round_2(pt.x));
                current_coords.push(round_2(pt.y));
                current_coords.push(round_2(pt.z));
                current_raw.push(raw);
            }
            if (pt.flags & TAXI_POINT_SPLIT_FLAG) != 0 && !current_coords.is_empty() {
                if let Some(m) = current_map.take() {
                    pieces.push(PolylinePiece {
                        map_id: m,
                        coords: std::mem::take(&mut current_coords),
                    });
                    raw_pieces.push(std::mem::take(&mut current_raw));
                }
            }
        }
    }

    if let Some(m) = current_map.take() {
        if !current_coords.is_empty() {
            pieces.push(PolylinePiece {
                map_id: m,
                coords: current_coords,
            });
            raw_pieces.push(current_raw);
        }
    }

    let first_piece = pieces.first()?;
    let last_piece = pieces.last()?;
    if first_piece.coords.len() < 3 || last_piece.coords.len() < 3 {
        return None;
    }
    let from = MapPoint {
        map_id: first_piece.map_id,
        x: first_piece.coords[0],
        y: first_piece.coords[1],
        z: first_piece.coords[2],
    };
    let lc = &last_piece.coords;
    let to = MapPoint {
        map_id: last_piece.map_id,
        x: lc[lc.len() - 3],
        y: lc[lc.len() - 2],
        z: lc[lc.len() - 1],
    };

    let mut distance_yd = 0.0_f64;
    for piece_pts in &raw_pieces {
        for pair in piece_pts.windows(2) {
            distance_yd += distance_3d_f64(pair[0], pair[1]);
        }
    }

    let mut leg = Leg {
        mode: LegMode::Flight,
        segment,
        from,
        to,
        geometry: LegGeometry::Path,
        polyline3d: pieces,
        duration_sec: round_1(duration_s),
        distance_yd: round_1(distance_yd),
        fare_copper,
        is_estimated,
        transport: Some(TransportRef::Flight {
            taxi_path_ids: path_ids.to_vec(),
            nodes,
        }),
        warnings: Vec::new(),
    };

    let dp = danger_profile(ctx.profile);
    let (warnings, _, _) = evaluate_leg_danger(ctx.data, ctx.masks, &dp, &leg);
    leg.warnings = warnings;
    Some(leg)
}

/// Builds a [`Leg`] for one [`RouteEdge::Ride`] hop.
fn build_ride_leg(
    segment: u32,
    route_key: &str,
    hop_idx: usize,
    has_next_edge: bool,
    ctx: &LegContext<'_>,
) -> Option<Leg> {
    let snapshot = ctx.data.snapshot();
    let constants = &snapshot.constants;
    let route = snapshot
        .transport_routes
        .iter()
        .find(|r| r.key == route_key)?;
    let hop = route.hops.get(hop_idx)?;
    let from_stop = route.stops.iter().find(|s| s.key == hop.from)?;
    let to_stop = route.stops.iter().find(|s| s.key == hop.to)?;

    let (api_kind, leg_mode) = map_route_kind(route.kind);
    let from = map_point_rounded(from_stop.map_id, from_stop.x, from_stop.y, from_stop.z);
    let to = map_point_rounded(to_stop.map_id, to_stop.x, to_stop.y, to_stop.z);

    let (geometry, polyline3d, distance_yd) =
        if route.kind == CuratedRouteKind::Portal || from_stop.map_id != to_stop.map_id {
            (
                LegGeometry::Points,
                vec![
                    PolylinePiece {
                        map_id: from.map_id,
                        coords: vec![from.x, from.y, from.z],
                    },
                    PolylinePiece {
                        map_id: to.map_id,
                        coords: vec![to.x, to.y, to.z],
                    },
                ],
                0.0,
            )
        } else {
            let dist = distance_3d_f64(
                [from_stop.x, from_stop.y, from_stop.z],
                [to_stop.x, to_stop.y, to_stop.z],
            );
            (
                LegGeometry::Straight,
                vec![PolylinePiece {
                    map_id: from.map_id,
                    coords: vec![from.x, from.y, from.z, to.x, to.y, to.z],
                }],
                round_1(dist),
            )
        };

    let mut duration_s = constants.board_s.value + hop.wait_s + hop.ride_s;
    let mut is_estimated =
        constants.board_s.is_estimated || hop.wait_is_estimated || hop.ride_is_estimated;
    if has_next_edge {
        duration_s += constants.alight_s.value;
        is_estimated |= constants.alight_s.is_estimated;
    }

    let mut leg = Leg {
        mode: leg_mode,
        segment,
        from,
        to,
        geometry,
        polyline3d,
        duration_sec: round_1(duration_s),
        distance_yd,
        fare_copper: route.fare_copper,
        is_estimated,
        transport: Some(TransportRef::Route {
            key: route.key.clone(),
            route_kind: api_kind,
            names: to_api_names(&route.names),
            from: RouteEnd {
                key: from_stop.key.clone(),
                names: to_api_names(&from_stop.names),
            },
            to: RouteEnd {
                key: to_stop.key.clone(),
                names: to_api_names(&to_stop.names),
            },
        }),
        warnings: Vec::new(),
    };

    let dp = danger_profile(ctx.profile);
    let (warnings, _, _) = evaluate_leg_danger(ctx.data, ctx.masks, &dp, &leg);
    leg.warnings = warnings;
    Some(leg)
}

/// Builds a [`Leg`] for [`RouteEdge::Hearth`].
fn build_hearth_leg(segment: u32, ctx: &LegContext<'_>) -> Option<Leg> {
    let hs = ctx.hearthstone?;
    let from = ctx
        .stops
        .get(usize::try_from(segment).ok()?)
        .map_or(hs.bind, |stop| stop.snapped);
    let to = hs.bind;
    let cast = &ctx.data.snapshot().constants.hearthstone_cast_s;

    let mut leg = Leg {
        mode: LegMode::Hearthstone,
        segment,
        from,
        to,
        geometry: LegGeometry::Points,
        polyline3d: vec![
            PolylinePiece {
                map_id: from.map_id,
                coords: vec![from.x, from.y, from.z],
            },
            PolylinePiece {
                map_id: to.map_id,
                coords: vec![to.x, to.y, to.z],
            },
        ],
        duration_sec: round_1(cast.value),
        distance_yd: 0.0,
        fare_copper: 0,
        is_estimated: cast.is_estimated || hs.level_guessed,
        transport: Some(TransportRef::Hearthstone { npc_id: hs.npc_id }),
        warnings: Vec::new(),
    };

    let dp = danger_profile(ctx.profile);
    let (warnings, _, _) = evaluate_leg_danger(ctx.data, ctx.masks, &dp, &leg);
    leg.warnings = warnings;
    Some(leg)
}

/// Materializes every edge of `route` into C5 [`Leg`]s for `segment`.
///
/// Consecutive [`RouteEdge::Flight`] edges merge into a single `flight` leg. Walk edges split into
/// mode runs with the 3-yard short-run merge (elevators never merge) and optional densification.
/// If `route.capped` is true, `search_capped` is attached to the first leg of the segment.
///
/// # Errors
/// [`OracleError`] if densification hits the planning deadline, ADT pin cap or an adapter error.
pub fn build_legs(
    segment: u32,
    route: &SegmentRoute,
    ctx: &LegContext<'_>,
    oracles: &mut dyn OracleSet,
) -> Result<LegsOutcome, OracleError> {
    let mut legs: Vec<Leg> = Vec::new();
    let mut densify_tiles_missing = false;
    let mut maps_used: BTreeSet<u32> = BTreeSet::new();

    let mut i = 0_usize;
    while i < route.edges.len() {
        match &route.edges[i] {
            RouteEdge::Walk { map_id, edge } => {
                let (walk_legs, lost_densify) =
                    build_walk_legs(segment, *map_id, edge, ctx, oracles, &mut maps_used)?;
                densify_tiles_missing |= lost_densify;
                legs.extend(walk_legs);
                i += 1;
            }
            RouteEdge::Flight { .. } => {
                let mut path_ids = Vec::new();
                while let Some(RouteEdge::Flight { path_id }) = route.edges.get(i) {
                    path_ids.push(*path_id);
                    i += 1;
                }
                let has_next = i < route.edges.len();
                if let Some(leg) = build_flight_leg(segment, &path_ids, has_next, ctx) {
                    legs.push(leg);
                }
            }
            RouteEdge::Ride { route_key, hop } => {
                let has_next = i + 1 < route.edges.len();
                if let Some(leg) = build_ride_leg(segment, route_key, *hop, has_next, ctx) {
                    legs.push(leg);
                }
                i += 1;
            }
            RouteEdge::Hearth => {
                if let Some(leg) = build_hearth_leg(segment, ctx) {
                    legs.push(leg);
                }
                i += 1;
            }
        }
    }

    if route.capped {
        if let Some(first_leg) = legs.first_mut() {
            first_leg
                .warnings
                .push(blank_warning(WarningCode::SearchCapped));
        }
    }

    Ok(LegsOutcome {
        legs,
        densify_tiles_missing,
        maps_used,
    })
}
