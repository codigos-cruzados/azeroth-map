//! End-to-end request planning (steps 3 to 7 of the request flow): snapping stops and bind,
//! multi-stop and hearthstone search across variants, leg materialization, danger annotation,
//! summary assembly and response warnings.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use navmesh::Generation;
use routedata::data::RouteData;
use serde_json::json;

use crate::api::{
    ErrorCode, Leg, NavGeneration, PlanError, RouteHearthstone, RouteResponseV1, RouteStop,
    RouteSummary, RouteVariant, RouterRouteRequestV1, Stub, Timing, Unavailable, UnavailableCode,
    Warning, WarningCode,
};
use crate::clock::{Clock, Deadline};
use crate::cost::{CostModel, UsableLink};
use crate::danger::{MaskCache, MaskExposure, MaskRegions, danger_profile, evaluate_leg_danger};
use crate::edgecache::{EdgeCache, RequestEdges};
use crate::legs::{LegContext, blank_warning, build_legs, map_point_from_world, round_1};
use crate::model::{PlanStats, ResolvedOptions, ResolvedProfile, TerminalId, VariantKind};
use crate::oracle::{OracleError, OracleSet, SnapInput, SnapResult, SnapRule, SnappedPoint};
use crate::search::{
    EvalBudget, RouteEdge, SearchContext, SegmentFailure, SegmentRequest, SegmentRoute,
    search_segment,
};
use crate::terminals::TerminalTable;
use crate::variants::{VariantOutcome, VariantOutcomes, select_variants};

/// Radius of the XY snap, in yards; a stop farther than this from walkable ground gives E8.
pub const SNAP_RADIUS_YD: f64 = 40.0;

/// A stop moved more than this many yards by the snap carries a `stub` (M12).
pub const STUB_MIN_YD: f64 = 0.5;

/// Headroom in milliseconds reserved after secondary variants for `build_legs` and `densify`.
const LEGS_RESERVE_MS: u64 = 500;

/// Maximum milliseconds allocated to the optional `safer` variant search.
const SAFER_MAX_MS: u64 = 1_500;

/// Maximum walk-edge evaluations allocated to the optional `safer` variant search.
const SAFER_MAX_EDGE_EVALS: u32 = 16;

/// Returns true when every segment is uncapped, has zero fare, and uses only ground/elevator walk edges.
///
/// When true, `fastest` is already optimal for both `cheapest` (minimum possible fare is 0, and
/// `fastest` minimizes duration) and `groundOnly` (no flight, ride, or hearthstone edges are used).
fn is_free_ground_route(segments: &[SegmentRoute]) -> bool {
    segments.iter().all(|seg| {
        !seg.capped
            && seg.fare_copper == 0
            && seg
                .edges
                .iter()
                .all(|edge| matches!(edge, RouteEdge::Walk { .. }))
    })
}

/// Computes a bounded deadline for secondary variants (`cheapest`, `groundOnly`, `safer`).
fn secondary_deadline(
    clock: &dyn Clock,
    request_deadline: Deadline,
    max_ms: Option<u64>,
) -> Deadline {
    request_deadline.capped_before(clock, LEGS_RESERVE_MS, max_ms)
}

/// Clones `ctx` with a tighter `deadline` for secondary variant evaluation.
fn search_ctx_with_deadline<'a>(ctx: &SearchContext<'a>, deadline: Deadline) -> SearchContext<'a> {
    SearchContext {
        data: ctx.data,
        terminals: ctx.terminals,
        nav_generations: ctx.nav_generations,
        profile: ctx.profile,
        cost: ctx.cost,
        safer_regions: ctx.safer_regions,
        exposure: ctx.exposure,
        edge_cache: ctx.edge_cache,
        request_edges: ctx.request_edges,
        clock: ctx.clock,
        deadline,
    }
}

/// Everything `Router::plan` holds for one request (cloned `Arc`s of the route state and the maps).
pub struct PlanInputs<'a> {
    /// Loaded route-data generation.
    pub route: &'a RouteData,
    /// Per-map snapped terminal tables.
    pub terminals: &'a BTreeMap<u32, TerminalTable>,
    /// Usable elevator links joined from the snapshot and navmesh.
    pub usable_links: &'a [UsableLink],
    /// Navmesh generation per loaded map.
    pub nav_generations: &'a BTreeMap<u32, Generation>,
    /// Maps that have at least one stale or unbaked elevator excluded from the join.
    pub maps_with_excluded_elevators: &'a BTreeSet<u32>,
    /// Cross-request LRU walk-edge cache.
    pub edge_cache: &'a EdgeCache,
    /// Per-generation LRU danger-mask cache.
    pub masks: &'a MaskCache,
    /// Injected monotonic clock.
    pub clock: &'a dyn Clock,
    /// Request planning deadline.
    pub deadline: Deadline,
}

/// Converts a hard [`OracleError`] into its C5 [`PlanError`].
fn oracle_error_to_plan(err: &OracleError, request_id: &str) -> PlanError {
    let code = match err {
        OracleError::DeadlinePassed => ErrorCode::RouteTimeout,
        OracleError::PinCapExceeded => ErrorCode::RouteTooLarge,
        OracleError::Adapter(_) => ErrorCode::InternalError,
    };
    PlanError::new(code, Some(request_id.to_owned()), Vec::new())
}

/// Converts a microsecond delta into `f64` milliseconds with microsecond resolution.
#[allow(
    clippy::cast_precision_loss,
    reason = "request elapsed microseconds fit well within exact f64 mantissa"
)]
fn elapsed_ms(start_us: u64, end_us: u64) -> f64 {
    (end_us.saturating_sub(start_us) as f64) / 1_000.0
}

/// Computes the signed improvement `with_hearth - without_hearth` under `objective` and returns
/// `true` when `with_hearth` is strictly better than `without_hearth`.
#[derive(Clone, Copy, Debug)]
struct HearthGain {
    primary_f64: f64,
    secondary_i128: i128,
    tertiary_f64: f64,
}

impl HearthGain {
    /// Computes the gain of `hearth` over `base` under `objective`, returning `Some(gain)` only
    /// when `hearth` strictly improves on `base`.
    fn compute(objective: VariantKind, base: &SegmentRoute, hearth: &SegmentRoute) -> Option<Self> {
        let gain = match objective {
            VariantKind::Fastest | VariantKind::GroundOnly => Self {
                primary_f64: hearth.duration_s - base.duration_s,
                secondary_i128: 0,
                tertiary_f64: 0.0,
            },
            VariantKind::Cheapest => {
                let fare_diff = i128::from(hearth.fare_copper) - i128::from(base.fare_copper);
                Self {
                    primary_f64: 0.0,
                    secondary_i128: fare_diff,
                    tertiary_f64: hearth.duration_s - base.duration_s,
                }
            }
            VariantKind::Safer => {
                let stops_diff = i128::from(hearth.danger_stops) - i128::from(base.danger_stops);
                Self {
                    primary_f64: hearth.danger_s - base.danger_s,
                    secondary_i128: stops_diff,
                    tertiary_f64: hearth.duration_s - base.duration_s,
                }
            }
        };
        let is_negative = match gain.primary_f64.total_cmp(&0.0) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => match gain.secondary_i128.cmp(&0) {
                Ordering::Less => true,
                Ordering::Greater => false,
                Ordering::Equal => gain.tertiary_f64 < 0.0,
            },
        };
        is_negative.then_some(gain)
    }

    /// Returns `Ordering::Less` when `self` is a strictly larger improvement (more negative) than `other`.
    fn cmp_better(&self, other: &Self) -> Ordering {
        self.primary_f64
            .total_cmp(&other.primary_f64)
            .then_with(|| self.secondary_i128.cmp(&other.secondary_i128))
            .then_with(|| self.tertiary_f64.total_cmp(&other.tertiary_f64))
    }
}

/// Outcome of planning all segments of one variant.
enum VariantPlanResult {
    /// Every segment succeeded.
    Planned(Vec<SegmentRoute>),
    /// At least one segment was proven unreachable (with the first failing segment index and failure).
    Unreachable(u32, SegmentFailure),
    /// A hard failure (`Timeout`, `TilesUnavailable`, `TooLarge`, `Internal`) occurred.
    HardError(u32, SegmentFailure),
}

/// Plans all segments of a single variant, applying the at-most-once hearthstone rule.
#[allow(
    clippy::too_many_lines,
    reason = "multi-stop variant planner with at-most-once hearthstone selection"
)]
fn plan_variant(
    objective: VariantKind,
    snapped_stops: &[SnappedPoint],
    snapped_bind: Option<&SnappedPoint>,
    ctx: &SearchContext<'_>,
    oracles: &mut dyn OracleSet,
    budget: &mut EvalBudget,
    stats: &mut PlanStats,
) -> VariantPlanResult {
    if ctx.deadline.passed(ctx.clock) {
        return VariantPlanResult::HardError(0, SegmentFailure::Timeout);
    }
    let seg_count = snapped_stops.len().saturating_sub(1);
    let allow_hearth = objective != VariantKind::GroundOnly && snapped_bind.is_some();

    let mut base_routes: Vec<Option<SegmentRoute>> = Vec::with_capacity(seg_count);
    let mut base_unreachable: Vec<(usize, SegmentFailure)> = Vec::new();

    for k in 0..seg_count {
        if ctx.deadline.passed(ctx.clock) {
            return VariantPlanResult::HardError(
                u32::try_from(k).unwrap_or(u32::MAX),
                SegmentFailure::Timeout,
            );
        }
        let seg_idx = u32::try_from(k).unwrap_or(u32::MAX);
        let req = SegmentRequest {
            index: seg_idx,
            from: &snapped_stops[k],
            to: &snapped_stops[k + 1],
            hearth: None,
            objective,
        };
        match search_segment(ctx, oracles, budget, stats, &req) {
            Ok(route) => base_routes.push(Some(route)),
            Err(err @ SegmentFailure::Unreachable { .. }) => {
                base_routes.push(None);
                base_unreachable.push((k, err));
            }
            Err(hard) => return VariantPlanResult::HardError(seg_idx, hard),
        }
    }

    if !allow_hearth {
        if let Some((k, err)) = base_unreachable.into_iter().next() {
            return VariantPlanResult::Unreachable(u32::try_from(k).unwrap_or(u32::MAX), err);
        }
        let routes = base_routes.into_iter().flatten().collect();
        return VariantPlanResult::Planned(routes);
    }

    // If more than one segment is unreachable without hearthstone, a single hearthstone cannot fix both.
    if base_unreachable.len() > 1 {
        let (k, err) = base_unreachable.into_iter().next().expect("non-empty");
        return VariantPlanResult::Unreachable(u32::try_from(k).unwrap_or(u32::MAX), err);
    }

    // If exactly one segment is unreachable without hearthstone, try hearthstone on that segment.
    if let Some((missing_k, missing_err)) = base_unreachable.into_iter().next() {
        let seg_idx = u32::try_from(missing_k).unwrap_or(u32::MAX);
        if ctx.deadline.passed(ctx.clock) {
            return VariantPlanResult::HardError(seg_idx, SegmentFailure::Timeout);
        }
        let req = SegmentRequest {
            index: seg_idx,
            from: &snapped_stops[missing_k],
            to: &snapped_stops[missing_k + 1],
            hearth: snapped_bind,
            objective,
        };
        match search_segment(ctx, oracles, budget, stats, &req) {
            Ok(hearth_route) => {
                base_routes[missing_k] = Some(hearth_route);
                let routes = base_routes.into_iter().flatten().collect();
                return VariantPlanResult::Planned(routes);
            }
            Err(SegmentFailure::Unreachable { .. }) => {
                return VariantPlanResult::Unreachable(seg_idx, missing_err);
            }
            Err(hard) => return VariantPlanResult::HardError(seg_idx, hard),
        }
    }

    // All segments succeeded without hearthstone; evaluate with hearthstone and pick the single best gain.
    let mut best_choice: Option<(usize, HearthGain, SegmentRoute)> = None;
    for k in 0..seg_count {
        let seg_idx = u32::try_from(k).unwrap_or(u32::MAX);
        if ctx.deadline.passed(ctx.clock) {
            return VariantPlanResult::HardError(seg_idx, SegmentFailure::Timeout);
        }
        let req = SegmentRequest {
            index: seg_idx,
            from: &snapped_stops[k],
            to: &snapped_stops[k + 1],
            hearth: snapped_bind,
            objective,
        };
        match search_segment(ctx, oracles, budget, stats, &req) {
            Ok(hearth_route) => {
                if let Some(base) = base_routes[k].as_ref() {
                    if let Some(gain) = HearthGain::compute(objective, base, &hearth_route) {
                        let is_better = best_choice.as_ref().is_none_or(|(_, best_gain, _)| {
                            gain.cmp_better(best_gain) == Ordering::Less
                        });
                        if is_better {
                            best_choice = Some((k, gain, hearth_route));
                        }
                    }
                }
            }
            Err(SegmentFailure::Unreachable { .. }) => {}
            Err(hard) => return VariantPlanResult::HardError(seg_idx, hard),
        }
    }

    if let Some((best_k, _, best_route)) = best_choice {
        base_routes[best_k] = Some(best_route);
    }
    let routes = base_routes.into_iter().flatten().collect();
    VariantPlanResult::Planned(routes)
}

/// Checks terminals referenced by `edges` and records any map where a used terminal has `tiles_missing`.
fn record_used_terminal_tiles_missing(
    data: &RouteData,
    terminals: &BTreeMap<u32, TerminalTable>,
    edges: &[RouteEdge],
    tiles_missing_maps: &mut BTreeSet<u32>,
) {
    let check_terminal = |id: &TerminalId, missing: &mut BTreeSet<u32>| {
        for table in terminals.values() {
            if let Some(term) = table.get(id) {
                if term.tiles_missing {
                    missing.insert(term.at.map_id);
                }
                break;
            }
        }
    };

    for edge in edges {
        match edge {
            RouteEdge::Flight { path_id } => {
                if let Some(path) = data.snapshot().taxi_paths.iter().find(|p| p.id == *path_id) {
                    check_terminal(&TerminalId::TaxiNode(path.from), tiles_missing_maps);
                    check_terminal(&TerminalId::TaxiNode(path.to), tiles_missing_maps);
                }
            }
            RouteEdge::Ride { route_key, hop } => {
                if let Some(route) = data
                    .snapshot()
                    .transport_routes
                    .iter()
                    .find(|r| r.key == *route_key)
                {
                    if let Some(hop_data) = route.hops.get(*hop) {
                        check_terminal(
                            &TerminalId::RouteStop {
                                route_key: route_key.clone(),
                                stop_key: hop_data.from.clone(),
                            },
                            tiles_missing_maps,
                        );
                        check_terminal(
                            &TerminalId::RouteStop {
                                route_key: route_key.clone(),
                                stop_key: hop_data.to.clone(),
                            },
                            tiles_missing_maps,
                        );
                    }
                }
            }
            RouteEdge::Walk { .. } | RouteEdge::Hearth => {}
        }
    }
}

/// Computes a [`RouteSummary`] by summing `legs` and evaluating final leg danger exposure.
fn summarize_legs(
    data: &RouteData,
    masks: &MaskCache,
    profile: &ResolvedProfile,
    legs: &[Leg],
) -> RouteSummary {
    let dp = danger_profile(profile);
    let mut duration_sec = 0.0_f64;
    let mut fare_copper = 0_u64;
    let mut distance_yd = 0.0_f64;
    let mut danger_sec = 0.0_f64;
    let mut danger_stops = 0_u32;
    let mut is_estimated = false;
    let mut warning_codes: Vec<WarningCode> = Vec::new();

    for leg in legs {
        duration_sec += leg.duration_sec;
        fare_copper = fare_copper.saturating_add(leg.fare_copper);
        distance_yd += leg.distance_yd;
        is_estimated |= leg.is_estimated;
        let (_, leg_danger_s, leg_danger_stops) = evaluate_leg_danger(data, masks, &dp, leg);
        danger_sec += leg_danger_s;
        danger_stops = danger_stops.saturating_add(leg_danger_stops);
        for warning in &leg.warnings {
            if !warning_codes.contains(&warning.code) {
                warning_codes.push(warning.code);
            }
        }
    }

    RouteSummary {
        duration_sec: round_1(duration_sec),
        fare_copper,
        distance_yd: round_1(distance_yd),
        danger_sec: round_1(danger_sec),
        danger_stops,
        is_estimated,
        warning_codes,
    }
}

/// Executes steps 3 to 7 of the request flow: snaps stops and bind, plans all applicable variants,
/// materializes legs, annotates danger and warnings, deduplicates and assembles `RouteResponseV1`.
///
/// # Errors
/// [`PlanError`] with E8 (`stop_unwalkable`), E9 (`unreachable`), E10 (`map_not_baked`),
/// E11 (`route_too_large`), E12 (`navmesh_unavailable`), E15 (`route_timeout`) or E17 (`internal_error`).
pub fn plan_request(
    inputs: &PlanInputs<'_>,
    request: &RouterRouteRequestV1,
    oracles: &mut dyn OracleSet,
) -> Result<(RouteResponseV1, PlanStats), PlanError> {
    plan_request_with_stats(inputs, request, oracles).map_err(|boxed| boxed.0)
}

/// Builds a [`RouteStop`] for `idx` after re-snapping to a floor alternative while measuring
/// `moved_yd` and `stub` from the original `orig_input`.
fn build_recovered_stop(
    idx: usize,
    orig_input: crate::api::StopInput,
    chosen: &SnappedPoint,
    all_floors: &[crate::model::MapPoint],
) -> RouteStop {
    let dx = f64::from(chosen.point.x) - orig_input.x;
    let dy = f64::from(chosen.point.y) - orig_input.y;
    let moved_f64 = dx.hypot(dy);
    let moved_rounded = round_1(moved_f64);
    let stub = (moved_f64 > STUB_MIN_YD).then_some(Stub {
        from: orig_input,
        moved_yd: moved_rounded,
    });
    let snapped_mp = map_point_from_world(chosen.map_id, chosen.point);
    let mut alternatives: Vec<crate::model::MapPoint> = all_floors
        .iter()
        .copied()
        .filter(|pt| {
            let same_z = (pt.z - snapped_mp.z).abs() < 0.05;
            let same_xy = (pt.x - snapped_mp.x).abs() < 0.5 && (pt.y - snapped_mp.y).abs() < 0.5;
            !(same_z && same_xy)
        })
        .collect();
    alternatives.sort_by(|a, b| b.z.total_cmp(&a.z));
    RouteStop {
        index: u32::try_from(idx).unwrap_or(u32::MAX),
        input: orig_input,
        snapped: snapped_mp,
        moved_yd: moved_rounded,
        stub,
        level_guessed: true,
        alternatives,
    }
}

/// Collects candidate `(stop_idx, alternative)` recovery plans for an unreachable segment whose
/// endpoint(s) had `z: None` (`level_guessed == true`) and non-empty `alternatives`.
fn recovery_candidates(
    request: &RouterRouteRequestV1,
    route_stops: &[RouteStop],
    seg_idx: usize,
) -> Vec<Vec<(usize, crate::model::MapPoint)>> {
    let eligible: Vec<usize> = [seg_idx, seg_idx.saturating_add(1)]
        .into_iter()
        .filter(|&i| {
            i < request.stops.len()
                && i < route_stops.len()
                && request.stops[i].z.is_none()
                && route_stops[i].level_guessed
                && !route_stops[i].alternatives.is_empty()
        })
        .collect();
    let mut out = Vec::new();
    for &i in &eligible {
        for &alt in &route_stops[i].alternatives {
            out.push(vec![(i, alt)]);
        }
    }
    if eligible.len() == 2 {
        let a = eligible[0];
        let b = eligible[1];
        for &alt_a in &route_stops[a].alternatives {
            for &alt_b in &route_stops[b].alternatives {
                out.push(vec![(a, alt_a), (b, alt_b)]);
            }
        }
    }
    out
}

/// Retries `plan_variant(VariantKind::Fastest)` using floor `alternatives` when a stop with
/// `z: None` landed on an isolated upper surface (such as Undercity's roof dome).
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "cohesive retry helper threading request, snap state, cost model, search context and oracle state"
)]
fn try_recover_unreachable_fastest(
    inputs: &PlanInputs<'_>,
    request: &RouterRouteRequestV1,
    cost: &CostModel,
    seg_idx: usize,
    route_stops: &mut [RouteStop],
    snapped_stops: &mut [SnappedPoint],
    snapped_bind: Option<&SnappedPoint>,
    tiles_missing_maps: &mut BTreeSet<u32>,
    search_ctx: &SearchContext<'_>,
    oracles: &mut dyn OracleSet,
    budget: &mut EvalBudget,
    stats: &mut PlanStats,
) -> Option<VariantPlanResult> {
    let candidates = recovery_candidates(request, route_stops, seg_idx);
    if candidates.is_empty() {
        return None;
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "SNAP_RADIUS_YD (40.0) is exact in f32"
    )]
    let snap_radius_f32 = SNAP_RADIUS_YD as f32;
    let base_snapped = snapped_stops.to_vec();
    let base_route_stops = route_stops.to_vec();

    for combo in candidates {
        if inputs.deadline.passed(inputs.clock) {
            return Some(VariantPlanResult::HardError(
                u32::try_from(seg_idx).unwrap_or(u32::MAX),
                SegmentFailure::Timeout,
            ));
        }
        let mut trial_snapped = base_snapped.clone();
        let mut trial_route_stops = base_route_stops.clone();
        let mut trial_tiles_missing = Vec::new();
        let mut ok = true;

        for (idx, alt) in combo {
            let Some(oracle) = oracles.oracle(alt.map_id) else {
                ok = false;
                break;
            };
            #[allow(
                clippy::cast_possible_truncation,
                reason = "world z coordinate fits in f32"
            )]
            let target_z = alt.z as f32;
            let snap_res = match oracle.snap(
                SnapInput {
                    map_id: alt.map_id,
                    x: alt.x,
                    y: alt.y,
                    z: Some(target_z),
                    radius_yd: snap_radius_f32,
                    rule: SnapRule::UserStop,
                },
                cost.cost_profile(),
            ) {
                Ok(res) => res,
                Err(err) => {
                    return Some(VariantPlanResult::HardError(
                        u32::try_from(seg_idx).unwrap_or(u32::MAX),
                        match err {
                            OracleError::DeadlinePassed => SegmentFailure::Timeout,
                            OracleError::PinCapExceeded => SegmentFailure::TooLarge,
                            OracleError::Adapter(nav_err) => {
                                SegmentFailure::Internal(nav_err.to_string())
                            }
                        },
                    ));
                }
            };
            match snap_res {
                SnapResult::Snapped {
                    at, tiles_missing, ..
                } => {
                    if tiles_missing {
                        trial_tiles_missing.push(alt.map_id);
                    }
                    let mut all_floors =
                        Vec::with_capacity(base_route_stops[idx].alternatives.len() + 1);
                    all_floors.push(base_route_stops[idx].snapped);
                    all_floors.extend_from_slice(&base_route_stops[idx].alternatives);
                    trial_route_stops[idx] =
                        build_recovered_stop(idx, request.stops[idx], &at, &all_floors);
                    trial_snapped[idx] = at;
                }
                SnapResult::TooFar { .. } => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }

        match plan_variant(
            VariantKind::Fastest,
            &trial_snapped,
            snapped_bind,
            search_ctx,
            oracles,
            budget,
            stats,
        ) {
            planned @ VariantPlanResult::Planned(_) => {
                snapped_stops.clone_from_slice(&trial_snapped);
                route_stops.clone_from_slice(&trial_route_stops);
                tiles_missing_maps.extend(trial_tiles_missing);
                return Some(planned);
            }
            VariantPlanResult::Unreachable(_, _) => {}
            hard @ VariantPlanResult::HardError(_, _) => return Some(hard),
        }
    }
    None
}

/// Demotes `safer` to `unavailable` with [`UnavailableCode::NoSaferRoute`] if materialized danger
/// at UI displayed whole-second precision (`summary.danger_sec.round()`, `summary.danger_stops`)
/// is not strictly lower than `fastest` (keeping `safer` when it reduces danger to exactly `0.0`
/// from a positive `fastest`), promoting any variant that referenced `same_as: Some(VariantKind::Safer)`.
fn demote_equal_danger_safer(variants: &mut Vec<RouteVariant>, unavailable: &mut Vec<Unavailable>) {
    let Some(fastest_summary) = variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .map(|v| (v.summary.danger_sec, v.summary.danger_stops))
    else {
        return;
    };
    let Some(safer_pos) = variants.iter().position(|v| v.kind == VariantKind::Safer) else {
        return;
    };
    let safer_summary = (
        variants[safer_pos].summary.danger_sec,
        variants[safer_pos].summary.danger_stops,
    );
    let safer_round = safer_summary.0.round();
    let fastest_round = fastest_summary.0.round();
    let strictly_safer = match safer_round.total_cmp(&fastest_round) {
        Ordering::Less => true,
        Ordering::Equal => {
            (safer_summary.0 == 0.0 && fastest_summary.0 > 0.0)
                || safer_summary.1 < fastest_summary.1
        }
        Ordering::Greater => false,
    };
    if strictly_safer {
        return;
    }

    let removed = variants.remove(safer_pos);
    let mut promoted_kind: Option<VariantKind> = None;
    for variant in variants.iter_mut() {
        if variant.same_as == Some(VariantKind::Safer) {
            if let Some(target_kind) = promoted_kind {
                variant.same_as = Some(target_kind);
            } else {
                variant.same_as = None;
                variant.summary = removed.summary.clone();
                variant.legs.clone_from(&removed.legs);
                promoted_kind = Some(variant.kind);
            }
        }
    }
    unavailable.push(Unavailable {
        kind: VariantKind::Safer,
        code: UnavailableCode::NoSaferRoute,
    });
}

/// Executes steps 3 to 7 of the request flow, returning collected [`PlanStats`] on both `Ok` and `Err`.
///
/// # Errors
/// `(PlanError, PlanStats)` with E8 (`stop_unwalkable`), E9 (`unreachable`), E10 (`map_not_baked`),
/// E11 (`route_too_large`), E12 (`navmesh_unavailable`), E15 (`route_timeout`) or E17 (`internal_error`).
#[allow(
    clippy::too_many_lines,
    reason = "sequential 5-stage request pipeline (snap, search, select, legs, assemble)"
)]
pub fn plan_request_with_stats(
    inputs: &PlanInputs<'_>,
    request: &RouterRouteRequestV1,
    oracles: &mut dyn OracleSet,
) -> Result<(RouteResponseV1, PlanStats), Box<(PlanError, PlanStats)>> {
    let req_id = &request.request_id;
    let profile = ResolvedProfile::from_request(request);
    let options = ResolvedOptions::from_request(request);
    let mut stats = PlanStats::default();
    let Ok(cost) = CostModel::new(
        &profile,
        &options,
        &inputs.route.snapshot().constants,
        inputs.usable_links,
    ) else {
        return Err(Box::new((
            PlanError::new(ErrorCode::InternalError, Some(req_id.clone()), Vec::new()),
            stats,
        )));
    };

    let mut maps_used: BTreeSet<u32> = BTreeSet::new();
    let mut touched_maps: BTreeSet<u32> = BTreeSet::new();
    let mut tiles_missing_maps: BTreeSet<u32> = BTreeSet::new();
    let mut response_warnings: Vec<Warning> = Vec::new();

    // Step 3: Snap every stop and the hearthstone bind point.
    let snap_start = inputs.clock.now_us();
    let mut route_stops: Vec<RouteStop> = Vec::with_capacity(request.stops.len());
    let mut snapped_stops: Vec<SnappedPoint> = Vec::with_capacity(request.stops.len());

    #[allow(
        clippy::cast_possible_truncation,
        reason = "SNAP_RADIUS_YD (40.0) is exact in f32"
    )]
    let snap_radius_f32 = SNAP_RADIUS_YD as f32;

    for (idx, stop) in request.stops.iter().enumerate() {
        if inputs.deadline.passed(inputs.clock) {
            stats.snap_ms = elapsed_ms(snap_start, inputs.clock.now_us());
            return Err(Box::new((
                PlanError::new(ErrorCode::RouteTimeout, Some(req_id.clone()), Vec::new()),
                stats,
            )));
        }
        let Some(oracle) = oracles.oracle(stop.map_id) else {
            stats.snap_ms = elapsed_ms(snap_start, inputs.clock.now_us());
            return Err(Box::new((
                PlanError::new(
                    ErrorCode::MapNotBaked,
                    Some(req_id.clone()),
                    vec![json!({ "stopIndex": idx, "mapId": stop.map_id })],
                ),
                stats,
            )));
        };
        maps_used.insert(stop.map_id);
        touched_maps.insert(stop.map_id);

        #[allow(
            clippy::cast_possible_truncation,
            reason = "world z coordinate fits in f32"
        )]
        let z_f32 = stop.z.map(|z| z as f32);
        let snap_res = match oracle.snap(
            SnapInput {
                map_id: stop.map_id,
                x: stop.x,
                y: stop.y,
                z: z_f32,
                radius_yd: snap_radius_f32,
                rule: SnapRule::UserStop,
            },
            cost.cost_profile(),
        ) {
            Ok(res) => res,
            Err(err) => {
                stats.snap_ms = elapsed_ms(snap_start, inputs.clock.now_us());
                return Err(Box::new((oracle_error_to_plan(&err, req_id), stats)));
            }
        };

        match snap_res {
            SnapResult::TooFar { nearest_yd, .. } => {
                let nearest = nearest_yd.map(|d| round_1(f64::from(d)));
                stats.snap_ms = elapsed_ms(snap_start, inputs.clock.now_us());
                return Err(Box::new((
                    PlanError::new(
                        ErrorCode::StopUnwalkable,
                        Some(req_id.clone()),
                        vec![json!({ "stopIndex": idx, "nearestYd": nearest })],
                    ),
                    stats,
                )));
            }
            SnapResult::Snapped {
                at,
                moved_yd,
                level_guessed,
                alternatives,
                tiles_missing,
            } => {
                if tiles_missing {
                    tiles_missing_maps.insert(stop.map_id);
                }
                let moved_f64 = f64::from(moved_yd);
                let moved_rounded = round_1(moved_f64);
                let stub = (moved_f64 > STUB_MIN_YD).then_some(Stub {
                    from: *stop,
                    moved_yd: moved_rounded,
                });
                let snapped_mp = map_point_from_world(at.map_id, at.point);
                let alts = alternatives
                    .into_iter()
                    .map(|pt| map_point_from_world(at.map_id, pt))
                    .collect();
                route_stops.push(RouteStop {
                    index: u32::try_from(idx).unwrap_or(u32::MAX),
                    input: *stop,
                    snapped: snapped_mp,
                    moved_yd: moved_rounded,
                    stub,
                    level_guessed,
                    alternatives: alts,
                });
                snapped_stops.push(at);
            }
        }
    }

    let mut snapped_bind: Option<SnappedPoint> = None;
    let mut route_hearthstone: Option<RouteHearthstone> = None;
    if let Some(hearth) = &profile.hearthstone {
        if inputs.deadline.passed(inputs.clock) {
            stats.snap_ms = elapsed_ms(snap_start, inputs.clock.now_us());
            return Err(Box::new((
                PlanError::new(ErrorCode::RouteTimeout, Some(req_id.clone()), Vec::new()),
                stats,
            )));
        }
        match hearth.bind {
            None => {
                response_warnings.push(blank_warning(WarningCode::HearthstoneBindMissing));
            }
            Some((bind_map_id, bx, by)) => {
                if let Some(oracle) = oracles.oracle(bind_map_id) {
                    maps_used.insert(bind_map_id);
                    let snap_res = match oracle.snap(
                        SnapInput {
                            map_id: bind_map_id,
                            x: bx,
                            y: by,
                            z: None,
                            radius_yd: snap_radius_f32,
                            rule: SnapRule::Bind,
                        },
                        cost.cost_profile(),
                    ) {
                        Ok(res) => res,
                        Err(err) => {
                            stats.snap_ms = elapsed_ms(snap_start, inputs.clock.now_us());
                            return Err(Box::new((oracle_error_to_plan(&err, req_id), stats)));
                        }
                    };
                    match snap_res {
                        SnapResult::TooFar { .. } => {
                            response_warnings
                                .push(blank_warning(WarningCode::HearthstoneBindUnreachable));
                        }
                        SnapResult::Snapped {
                            at,
                            level_guessed,
                            alternatives,
                            tiles_missing,
                            ..
                        } => {
                            if tiles_missing {
                                tiles_missing_maps.insert(bind_map_id);
                            }
                            let bind_mp = map_point_from_world(at.map_id, at.point);
                            let alts = alternatives
                                .into_iter()
                                .map(|pt| map_point_from_world(at.map_id, pt))
                                .collect();
                            route_hearthstone = Some(RouteHearthstone {
                                npc_id: hearth.npc_id.unwrap_or(0),
                                bind: bind_mp,
                                level_guessed,
                                alternatives: alts,
                            });
                            snapped_bind = Some(at);
                        }
                    }
                } else {
                    response_warnings.push(blank_warning(WarningCode::HearthstoneBindUnreachable));
                }
            }
        }
    }
    let snap_end = inputs.clock.now_us();
    stats.snap_ms = elapsed_ms(snap_start, snap_end);

    // Steps 4 & 5: Search fastest, cheapest, groundOnly, then safer when fastest is exposed.
    let search_start = inputs.clock.now_us();
    let request_edges = RefCell::new(RequestEdges::new());
    let mut budget = EvalBudget::default();
    let all_map_ids = inputs
        .nav_generations
        .keys()
        .copied()
        .chain(inputs.terminals.keys().copied())
        .chain(request.stops.iter().map(|s| s.map_id));
    let safer_regions = MaskRegions::new(inputs.route, inputs.masks, &profile, all_map_ids);
    let exposure = MaskExposure::new(inputs.route, inputs.masks, &profile);

    let search_ctx = SearchContext {
        data: inputs.route,
        terminals: inputs.terminals,
        nav_generations: inputs.nav_generations,
        profile: &profile,
        cost: &cost,
        safer_regions: Some(&safer_regions),
        exposure: &exposure,
        edge_cache: inputs.edge_cache,
        request_edges: &request_edges,
        clock: inputs.clock,
        deadline: inputs.deadline,
    };

    let fastest_segments = match plan_variant(
        VariantKind::Fastest,
        &snapped_stops,
        snapped_bind.as_ref(),
        &search_ctx,
        oracles,
        &mut budget,
        &mut stats,
    ) {
        VariantPlanResult::Planned(segments) => segments,
        VariantPlanResult::Unreachable(seg, err) => {
            match try_recover_unreachable_fastest(
                inputs,
                request,
                &cost,
                seg as usize,
                &mut route_stops,
                &mut snapped_stops,
                snapped_bind.as_ref(),
                &mut tiles_missing_maps,
                &search_ctx,
                oracles,
                &mut budget,
                &mut stats,
            ) {
                Some(VariantPlanResult::Planned(segments)) => segments,
                Some(VariantPlanResult::HardError(h_seg, h_err)) => {
                    stats.search_ms = elapsed_ms(search_start, inputs.clock.now_us());
                    return Err(Box::new((
                        h_err.into_plan_error(Some(req_id.clone()), h_seg),
                        stats,
                    )));
                }
                Some(VariantPlanResult::Unreachable(_, _)) | None => {
                    stats.search_ms = elapsed_ms(search_start, inputs.clock.now_us());
                    return Err(Box::new((
                        err.into_plan_error(Some(req_id.clone()), seg),
                        stats,
                    )));
                }
            }
        }
        VariantPlanResult::HardError(seg, err) => {
            stats.search_ms = elapsed_ms(search_start, inputs.clock.now_us());
            return Err(Box::new((
                err.into_plan_error(Some(req_id.clone()), seg),
                stats,
            )));
        }
    };

    let fastest_exposed = fastest_segments
        .iter()
        .any(|seg| seg.danger_s > 0.0 || seg.danger_stops > 0);
    let fastest_is_free_ground = is_free_ground_route(&fastest_segments);

    let cheapest_outcome = if options.variants.contains(&VariantKind::Cheapest) {
        if fastest_is_free_ground {
            VariantOutcome::Planned(fastest_segments.clone())
        } else {
            let cheapest_ctx = search_ctx_with_deadline(
                &search_ctx,
                secondary_deadline(inputs.clock, inputs.deadline, None),
            );
            match plan_variant(
                VariantKind::Cheapest,
                &snapped_stops,
                snapped_bind.as_ref(),
                &cheapest_ctx,
                oracles,
                &mut budget,
                &mut stats,
            ) {
                VariantPlanResult::Planned(segments) => VariantOutcome::Planned(segments),
                VariantPlanResult::Unreachable(_, _)
                | VariantPlanResult::HardError(_, SegmentFailure::Timeout) => {
                    VariantOutcome::NoRoute
                }
                VariantPlanResult::HardError(seg, err) => {
                    stats.search_ms = elapsed_ms(search_start, inputs.clock.now_us());
                    return Err(Box::new((
                        err.into_plan_error(Some(req_id.clone()), seg),
                        stats,
                    )));
                }
            }
        }
    } else {
        VariantOutcome::NotRequested
    };

    let ground_outcome = if options.variants.contains(&VariantKind::GroundOnly) {
        if fastest_is_free_ground {
            VariantOutcome::Planned(fastest_segments.clone())
        } else {
            let ground_ctx = search_ctx_with_deadline(
                &search_ctx,
                secondary_deadline(inputs.clock, inputs.deadline, None),
            );
            match plan_variant(
                VariantKind::GroundOnly,
                &snapped_stops,
                None,
                &ground_ctx,
                oracles,
                &mut budget,
                &mut stats,
            ) {
                VariantPlanResult::Planned(segments) => VariantOutcome::Planned(segments),
                VariantPlanResult::Unreachable(_, _)
                | VariantPlanResult::HardError(_, SegmentFailure::Timeout) => {
                    VariantOutcome::NoRoute
                }
                VariantPlanResult::HardError(seg, err) => {
                    stats.search_ms = elapsed_ms(search_start, inputs.clock.now_us());
                    return Err(Box::new((
                        err.into_plan_error(Some(req_id.clone()), seg),
                        stats,
                    )));
                }
            }
        }
    } else {
        VariantOutcome::NotRequested
    };

    let safer_outcome = if options.variants.contains(&VariantKind::Safer) && fastest_exposed {
        let safer_ctx = search_ctx_with_deadline(
            &search_ctx,
            secondary_deadline(inputs.clock, inputs.deadline, Some(SAFER_MAX_MS)),
        );
        let mut safer_budget = EvalBudget::new(budget.remaining().min(SAFER_MAX_EDGE_EVALS));
        match plan_variant(
            VariantKind::Safer,
            &snapped_stops,
            snapped_bind.as_ref(),
            &safer_ctx,
            oracles,
            &mut safer_budget,
            &mut stats,
        ) {
            VariantPlanResult::Planned(segments) => VariantOutcome::Planned(segments),
            VariantPlanResult::Unreachable(_, _)
            | VariantPlanResult::HardError(_, SegmentFailure::Timeout) => VariantOutcome::NoRoute,
            VariantPlanResult::HardError(seg, err) => {
                stats.search_ms = elapsed_ms(search_start, inputs.clock.now_us());
                return Err(Box::new((
                    err.into_plan_error(Some(req_id.clone()), seg),
                    stats,
                )));
            }
        }
    } else {
        VariantOutcome::NotRequested
    };

    let selection = select_variants(
        &options.variants,
        VariantOutcomes {
            fastest: VariantOutcome::Planned(fastest_segments),
            safer: safer_outcome,
            cheapest: cheapest_outcome,
            ground_only: ground_outcome,
        },
    );
    let search_end = inputs.clock.now_us();
    stats.search_ms = elapsed_ms(search_start, search_end);

    // Step 6: Materialize legs, annotate danger & warnings, assemble summaries and response.
    let legs_start = inputs.clock.now_us();
    let leg_ctx = LegContext {
        data: inputs.route,
        profile: &profile,
        cost: &cost,
        options: &options,
        masks: inputs.masks,
        clock: inputs.clock,
        deadline: inputs.deadline,
        stops: &route_stops,
        hearthstone: route_hearthstone.as_ref(),
    };

    let mut variants: Vec<RouteVariant> = Vec::with_capacity(selection.shown.len());
    for shown in selection.shown {
        if let Some(earlier_kind) = shown.same_as {
            let copied_summary = variants
                .iter()
                .find(|v| v.kind == earlier_kind)
                .map_or_else(
                    || RouteSummary {
                        duration_sec: 0.0,
                        fare_copper: 0,
                        distance_yd: 0.0,
                        danger_sec: 0.0,
                        danger_stops: 0,
                        is_estimated: false,
                        warning_codes: Vec::new(),
                    },
                    |v| v.summary.clone(),
                );
            variants.push(RouteVariant {
                kind: shown.kind,
                same_as: Some(earlier_kind),
                fully_avoids_danger: shown.fully_avoids_danger,
                summary: copied_summary,
                legs: Vec::new(),
            });
            continue;
        }

        let mut variant_legs: Vec<Leg> = Vec::new();
        for (seg_idx, seg_route) in shown.segments.iter().enumerate() {
            record_used_terminal_tiles_missing(
                inputs.route,
                inputs.terminals,
                &seg_route.edges,
                &mut tiles_missing_maps,
            );
            for edge in &seg_route.edges {
                if let RouteEdge::Walk { map_id, .. } = edge {
                    maps_used.insert(*map_id);
                }
            }
            let outcome = match build_legs(
                u32::try_from(seg_idx).unwrap_or(u32::MAX),
                seg_route,
                &leg_ctx,
                oracles,
            ) {
                Ok(out) => out,
                Err(err) => {
                    stats.legs_ms = elapsed_ms(legs_start, inputs.clock.now_us());
                    return Err(Box::new((oracle_error_to_plan(&err, req_id), stats)));
                }
            };
            maps_used.extend(outcome.maps_used);
            for leg in &outcome.legs {
                touched_maps.insert(leg.from.map_id);
                touched_maps.insert(leg.to.map_id);
                for piece in &leg.polyline3d {
                    touched_maps.insert(piece.map_id);
                }
            }
            variant_legs.extend(outcome.legs);
        }

        let summary = summarize_legs(inputs.route, inputs.masks, &profile, &variant_legs);
        variants.push(RouteVariant {
            kind: shown.kind,
            same_as: None,
            fully_avoids_danger: shown.fully_avoids_danger,
            summary,
            legs: variant_legs,
        });
    }

    for &map_id in &touched_maps {
        if inputs.maps_with_excluded_elevators.contains(&map_id) {
            let mut w = blank_warning(WarningCode::TransportDataMissing);
            w.map_id = Some(map_id);
            response_warnings.push(w);
        }
    }
    for &map_id in &tiles_missing_maps {
        let mut w = blank_warning(WarningCode::TilesMissing);
        w.map_id = Some(map_id);
        response_warnings.push(w);
    }

    let nav_gens: Vec<NavGeneration> = maps_used
        .iter()
        .filter_map(|map_id| {
            inputs
                .nav_generations
                .get(map_id)
                .map(|nav_gen| NavGeneration {
                    map_id: *map_id,
                    generation: nav_gen.to_hex(),
                })
        })
        .collect();

    let mut unavailable: Vec<Unavailable> = selection
        .unavailable
        .into_iter()
        .map(|(kind, code)| Unavailable { kind, code })
        .collect();
    demote_equal_danger_safer(&mut variants, &mut unavailable);

    let legs_end = inputs.clock.now_us();
    stats.legs_ms = elapsed_ms(legs_start, legs_end);
    stats.variants_returned = u32::try_from(variants.len()).unwrap_or(u32::MAX);

    let response = RouteResponseV1 {
        version: 1,
        request_id: req_id.clone(),
        generations: crate::api::Generations {
            route_data: inputs.route.generation().to_owned(),
            nav: nav_gens,
        },
        stops: route_stops,
        hearthstone: route_hearthstone,
        variants,
        unavailable,
        warnings: response_warnings,
        timing: Timing {
            total_ms: stats.snap_ms + stats.search_ms + stats.legs_ms,
            snap_ms: stats.snap_ms,
            search_ms: stats.search_ms,
            legs_ms: stats.legs_ms,
            adts_loaded: stats.adts_loaded,
            edge_evals: stats.edge_evals,
        },
    };

    Ok((response, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(danger_sec: f64, danger_stops: u32) -> RouteSummary {
        RouteSummary {
            duration_sec: 10.0,
            fare_copper: 0,
            distance_yd: 50.0,
            danger_sec,
            danger_stops,
            is_estimated: false,
            warning_codes: Vec::new(),
        }
    }

    #[test]
    fn demote_equal_danger_safer_promotes_same_as_dependents() {
        let mut variants = vec![
            RouteVariant {
                kind: VariantKind::Fastest,
                same_as: None,
                fully_avoids_danger: None,
                summary: summary(183.0, 0),
                legs: Vec::new(),
            },
            RouteVariant {
                kind: VariantKind::Safer,
                same_as: None,
                fully_avoids_danger: Some(false),
                summary: summary(183.0, 0),
                legs: Vec::new(),
            },
            RouteVariant {
                kind: VariantKind::Cheapest,
                same_as: Some(VariantKind::Safer),
                fully_avoids_danger: None,
                summary: summary(183.0, 0),
                legs: Vec::new(),
            },
            RouteVariant {
                kind: VariantKind::GroundOnly,
                same_as: Some(VariantKind::Safer),
                fully_avoids_danger: None,
                summary: summary(183.0, 0),
                legs: Vec::new(),
            },
        ];
        let mut unavailable = Vec::new();
        demote_equal_danger_safer(&mut variants, &mut unavailable);

        assert!(variants.iter().all(|v| v.kind != VariantKind::Safer));
        assert_eq!(
            unavailable,
            vec![Unavailable {
                kind: VariantKind::Safer,
                code: UnavailableCode::NoSaferRoute,
            }]
        );
        let cheapest = variants
            .iter()
            .find(|v| v.kind == VariantKind::Cheapest)
            .expect("cheapest");
        assert_eq!(cheapest.same_as, None);
        let ground = variants
            .iter()
            .find(|v| v.kind == VariantKind::GroundOnly)
            .expect("groundOnly");
        assert_eq!(ground.same_as, Some(VariantKind::Cheapest));
    }

    #[test]
    fn demote_equal_danger_safer_keeps_strictly_fewer_danger_stops() {
        let mut variants = vec![
            RouteVariant {
                kind: VariantKind::Fastest,
                same_as: None,
                fully_avoids_danger: None,
                summary: summary(10.0, 2),
                legs: Vec::new(),
            },
            RouteVariant {
                kind: VariantKind::Safer,
                same_as: None,
                fully_avoids_danger: Some(false),
                summary: summary(10.0, 1),
                legs: Vec::new(),
            },
        ];
        let mut unavailable = Vec::new();
        demote_equal_danger_safer(&mut variants, &mut unavailable);
        assert!(variants.iter().any(|v| v.kind == VariantKind::Safer));
        assert!(unavailable.is_empty());
    }

    #[test]
    fn build_recovered_stop_emits_stub_when_moved_over_half_yard() {
        let orig = crate::api::StopInput {
            map_id: 0,
            x: 10.0,
            y: 20.0,
            z: None,
        };
        let chosen = SnappedPoint {
            map_id: 0,
            point: navmesh::WorldPoint {
                x: 12.0,
                y: 20.0,
                z: -5.0,
            },
            handle: 7,
        };
        let all_floors = vec![
            crate::model::MapPoint {
                map_id: 0,
                x: 10.0,
                y: 20.0,
                z: 50.0,
            },
            crate::model::MapPoint {
                map_id: 0,
                x: 12.0,
                y: 20.0,
                z: -5.0,
            },
            crate::model::MapPoint {
                map_id: 0,
                x: 10.0,
                y: 20.0,
                z: 10.0,
            },
        ];
        let stop = build_recovered_stop(0, orig, &chosen, &all_floors);
        assert!((stop.moved_yd - 2.0).abs() < 1e-6);
        assert!(stop.stub.is_some());
        assert!(stop.level_guessed);
        assert_eq!(stop.alternatives.len(), 2);
        assert!((stop.alternatives[0].z - 50.0).abs() < 1e-6);
        assert!((stop.alternatives[1].z - 10.0).abs() < 1e-6);
    }

    #[test]
    fn demote_equal_danger_safer_uses_whole_second_precision_and_zero_exception() {
        let mut variants = Vec::new();
        let mut unavailable = Vec::new();
        demote_equal_danger_safer(&mut variants, &mut unavailable);
        assert!(unavailable.is_empty());

        variants.push(RouteVariant {
            kind: VariantKind::Fastest,
            same_as: None,
            fully_avoids_danger: None,
            summary: summary(12.0, 0),
            legs: Vec::new(),
        });
        demote_equal_danger_safer(&mut variants, &mut unavailable);
        assert!(unavailable.is_empty());

        // 11.9 s vs 12.0 s both display as 12 s and safer does not reduce stops (5 vs 0) -> demoted.
        variants.push(RouteVariant {
            kind: VariantKind::Safer,
            same_as: None,
            fully_avoids_danger: Some(false),
            summary: summary(11.9, 5),
            legs: Vec::new(),
        });
        demote_equal_danger_safer(&mut variants, &mut unavailable);
        assert!(variants.iter().all(|v| v.kind != VariantKind::Safer));
        assert_eq!(unavailable.len(), 1);

        // 11.0 s vs 12.0 s differs by a whole second -> kept.
        unavailable.clear();
        variants.push(RouteVariant {
            kind: VariantKind::Safer,
            same_as: None,
            fully_avoids_danger: Some(false),
            summary: summary(11.0, 5),
            legs: Vec::new(),
        });
        demote_equal_danger_safer(&mut variants, &mut unavailable);
        assert!(variants.iter().any(|v| v.kind == VariantKind::Safer));
        assert!(unavailable.is_empty());

        // 0.0 s vs 0.4 s rounds to 0 s on both, but zero-danger exception keeps safer.
        variants[0].summary = summary(0.4, 0);
        variants[1].summary = summary(0.0, 0);
        demote_equal_danger_safer(&mut variants, &mut unavailable);
        assert!(variants.iter().any(|v| v.kind == VariantKind::Safer));
        assert!(unavailable.is_empty());
    }
}
