//! Danger profile mapping, bounded LRU danger-mask cache, `safer` region rules, exposure sampling
//! and warning conversion.
//!
//! All danger classification rules (`zoneMinLevel > level + LEVEL_MARGIN`, sanctuaries, unknown levels,
//! enemy hubs) live in `routedata::danger`; this module only adapts them for the planner and leg builder.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use navmesh::{PenaltyFactor, RegionCost, RegionRule, WorldPoint};
use routedata::danger::{DangerFinding, DangerMask, DangerProfile, Faction};
use routedata::data::{AreaAt, RouteData};

use crate::api::{HubFaction, Leg, Warning, WarningCode};
use crate::cost::DangerKey;
use crate::model::{LegMode, ResolvedProfile};
use crate::oracle::WalkEdge;
use crate::search::{Exposure, SaferRegions};

/// Sampling spacing in yards along ground legs for danger exposure (half a terrain chunk).
pub const DANGER_SAMPLE_YD: f64 = 16.667;

/// Maximum number of per-map danger masks held by [`MaskCache`] (LRU).
pub const DANGER_MASK_CACHE_ENTRIES: usize = 32;

/// Cost multiplier applied to dangerous polygons during `safer`'s fallback penalty pass.
pub const SAFER_PENALTY_FACTOR: f32 = 20.0;

/// Builds a `routedata::danger::DangerProfile` from a validated [`ResolvedProfile`].
#[must_use]
pub fn danger_profile(profile: &ResolvedProfile) -> DangerProfile {
    DangerProfile {
        faction: profile.faction,
        level: u16::from(profile.level),
        enemy_hub_warnings: profile.enemy_hub_warnings,
    }
}

/// Builds the hashable [`DangerKey`] of a [`ResolvedProfile`].
#[must_use]
pub fn danger_key(profile: &ResolvedProfile) -> DangerKey {
    danger_key_from_profile(danger_profile(profile))
}

/// Builds the hashable [`DangerKey`] of a [`DangerProfile`].
fn danger_key_from_profile(profile: DangerProfile) -> DangerKey {
    let faction_mask = match profile.faction {
        Faction::Alliance => 0x1,
        Faction::Horde => 0x2,
    };
    DangerKey {
        faction_mask,
        level: profile.level,
        enemy_hub_warnings: profile.enemy_hub_warnings,
    }
}

/// Cache key of one [`MaskCache`] entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MaskCacheKey {
    map_id: u32,
    danger: DangerKey,
}

/// Per route-data generation bounded LRU cache of [`DangerMask`]s; `Send + Sync`.
pub struct MaskCache {
    capacity: usize,
    entries: Mutex<Vec<(MaskCacheKey, Option<Arc<DangerMask>>)>>,
}

impl Default for MaskCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MaskCache {
    /// Creates an empty cache bounded by [`DANGER_MASK_CACHE_ENTRIES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DANGER_MASK_CACHE_ENTRIES)
    }

    /// Creates an empty cache with an explicit entry limit.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::new()),
        }
    }

    /// Returns the cached danger mask for `(map_id, profile)`, computing and caching it on miss.
    ///
    /// A map without an area grid caches and returns `None`.
    #[must_use]
    pub fn mask(
        &self,
        data: &RouteData,
        map_id: u32,
        profile: &DangerProfile,
    ) -> Option<Arc<DangerMask>> {
        let key = MaskCacheKey {
            map_id,
            danger: danger_key_from_profile(*profile),
        };
        {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
                let entry = guard.remove(pos);
                let result = entry.1.clone();
                guard.push(entry);
                return result;
            }
        }

        let computed = data.danger_mask(map_id, profile).map(Arc::new);
        if self.capacity == 0 {
            return computed;
        }

        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
            let entry = guard.remove(pos);
            let result = entry.1.clone();
            guard.push(entry);
            return result;
        }
        if guard.len() >= self.capacity {
            guard.remove(0);
        }
        guard.push((key, computed.clone()));
        computed
    }

    /// Returns the current number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.len()
    }

    /// Returns true when the cache holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// O(1) navmesh [`RegionRule`] backed by a map's [`DangerMask`].
#[derive(Clone, Debug)]
pub struct DangerRegion {
    mask: Arc<DangerMask>,
    mode: RegionCost,
}

impl DangerRegion {
    /// Creates a region rule returning `mode` on dangerous cells and [`RegionCost::Free`] elsewhere.
    #[must_use]
    pub fn new(mask: Arc<DangerMask>, mode: RegionCost) -> Self {
        Self { mask, mode }
    }

    /// Creates a region rule that blocks dangerous cells (`RegionCost::Blocked`).
    #[must_use]
    pub fn blocked(mask: Arc<DangerMask>) -> Self {
        Self::new(mask, RegionCost::Blocked)
    }

    /// Creates a region rule that penalizes dangerous cells by [`SAFER_PENALTY_FACTOR`].
    ///
    /// # Panics
    /// Never panics: [`SAFER_PENALTY_FACTOR`] is a finite multiplier >= 1.0.
    #[must_use]
    pub fn penalty(mask: Arc<DangerMask>) -> Self {
        let factor = PenaltyFactor::new(SAFER_PENALTY_FACTOR)
            .expect("SAFER_PENALTY_FACTOR is finite and >= 1.0");
        Self::new(mask, RegionCost::Penalty(factor))
    }
}

impl RegionRule for DangerRegion {
    fn rule(&self, centroid: WorldPoint) -> RegionCost {
        if self
            .mask
            .is_dangerous_at(f64::from(centroid.x), f64::from(centroid.y))
        {
            self.mode
        } else {
            RegionCost::Free
        }
    }

    fn area_cost(&self, area_id: u32) -> Option<RegionCost> {
        if self.mask.is_area_dangerous(area_id) {
            Some(self.mode)
        } else {
            Some(RegionCost::Free)
        }
    }

    fn area_mode(&self) -> Option<RegionCost> {
        Some(self.mode)
    }

    fn region_fingerprint(&self) -> Option<u64> {
        let mut hash = self.mask.fingerprint();
        let mode_bits: u64 = match self.mode {
            RegionCost::Free => 1,
            RegionCost::Blocked => 2,
            RegionCost::Penalty(factor) => {
                0x1000_0000_0000_0000 | u64::from(factor.get().to_bits())
            }
        };
        for byte in mode_bits.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        Some(hash)
    }
}

/// Per-map [`SaferRegions`] holding `Blocked` and `Penalty(SAFER_PENALTY_FACTOR)` rules for a request.
pub struct MaskRegions<'a> {
    key: DangerKey,
    rules: BTreeMap<u32, (DangerRegion, DangerRegion)>,
    _lifetime: PhantomData<&'a RouteData>,
}

impl<'a> MaskRegions<'a> {
    /// Builds per-map `Blocked` and `Penalty` region rules for every `map_id` in `map_ids` that has
    /// an area grid in `data`.
    #[must_use]
    pub fn new(
        data: &'a RouteData,
        masks: &'a MaskCache,
        profile: &ResolvedProfile,
        map_ids: impl IntoIterator<Item = u32>,
    ) -> Self {
        let dp = danger_profile(profile);
        let key = danger_key_from_profile(dp);
        let mut rules = BTreeMap::new();
        for map_id in map_ids {
            if rules.contains_key(&map_id) {
                continue;
            }
            if let Some(mask) = masks.mask(data, map_id, &dp) {
                let blocked = DangerRegion::blocked(Arc::clone(&mask));
                let penalty = DangerRegion::penalty(mask);
                rules.insert(map_id, (blocked, penalty));
            }
        }
        Self {
            key,
            rules,
            _lifetime: PhantomData,
        }
    }
}

impl SaferRegions for MaskRegions<'_> {
    fn blocked(&self, map_id: u32) -> Option<&dyn RegionRule> {
        self.rules
            .get(&map_id)
            .map(|(blocked, _)| blocked as &dyn RegionRule)
    }

    fn penalty(&self, map_id: u32) -> Option<&dyn RegionRule> {
        self.rules
            .get(&map_id)
            .map(|(_, penalty)| penalty as &dyn RegionRule)
    }

    fn key(&self) -> DangerKey {
        self.key
    }
}

/// Danger exposure evaluator implementing [`Exposure`] over `RouteData` and [`MaskCache`].
pub struct MaskExposure<'a> {
    data: &'a RouteData,
    masks: &'a MaskCache,
    profile: DangerProfile,
}

impl<'a> MaskExposure<'a> {
    /// Builds an exposure evaluator for `profile` backed by `data` and `masks`.
    #[must_use]
    pub fn new(data: &'a RouteData, masks: &'a MaskCache, profile: &ResolvedProfile) -> Self {
        Self {
            data,
            masks,
            profile: danger_profile(profile),
        }
    }
}

/// Samples a single straight segment `a -> b` of duration `duration_s` every [`DANGER_SAMPLE_YD`]
/// yards and at both endpoints, attributing half-interval time weights to each sample.
fn sample_segment_danger_s(
    mask: &DangerMask,
    start: [f64; 3],
    end: [f64; 3],
    duration_s: f64,
) -> f64 {
    if duration_s <= 0.0 {
        return 0.0;
    }
    let dx = end[0] - start[0];
    let dy = end[1] - start[1];
    let dz = end[2] - start[2];
    let len = (dx * dx + dy * dy + dz * dz).sqrt();
    if len <= 0.0 {
        return if mask.is_dangerous_at(start[0], start[1]) {
            duration_s
        } else {
            0.0
        };
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "segment step count is a small positive integer bounded by world size"
    )]
    let steps = (len / DANGER_SAMPLE_YD).ceil().max(1.0) as usize;
    #[allow(
        clippy::cast_precision_loss,
        reason = "step count is well within exact f64 mantissa"
    )]
    let steps_f64 = steps as f64;
    let step_dt = duration_s / steps_f64;
    let mut danger = 0.0_f64;
    for idx in 0..=steps {
        #[allow(
            clippy::cast_precision_loss,
            reason = "sample index is well within exact f64 mantissa"
        )]
        let frac = (idx as f64) / steps_f64;
        let sx = start[0] + dx * frac;
        let sy = start[1] + dy * frac;
        if mask.is_dangerous_at(sx, sy) {
            let weight = if idx == 0 || idx == steps {
                0.5 * step_dt
            } else {
                step_dt
            };
            danger += weight;
        }
    }
    danger
}

/// Computes seconds spent in known dangerous cells along `points` with total `duration_s`.
///
/// Duration is distributed across segments proportionally to 3D segment length, and each segment is
/// sampled every [`DANGER_SAMPLE_YD`] yards and at its corners with half-interval weights.
#[must_use]
pub fn polyline_danger_s(mask: &DangerMask, points: &[[f64; 3]], duration_s: f64) -> f64 {
    if points.len() < 2 || duration_s <= 0.0 {
        return 0.0;
    }
    let mut total_len = 0.0_f64;
    for pair in points.windows(2) {
        let dx = pair[1][0] - pair[0][0];
        let dy = pair[1][1] - pair[0][1];
        let dz = pair[1][2] - pair[0][2];
        total_len += (dx * dx + dy * dy + dz * dz).sqrt();
    }
    if total_len <= 0.0 {
        return if mask.is_dangerous_at(points[0][0], points[0][1]) {
            duration_s
        } else {
            0.0
        };
    }
    let mut danger = 0.0_f64;
    for pair in points.windows(2) {
        let dx = pair[1][0] - pair[0][0];
        let dy = pair[1][1] - pair[0][1];
        let dz = pair[1][2] - pair[0][2];
        let seg_len = (dx * dx + dy * dy + dz * dz).sqrt();
        let seg_dt = duration_s * (seg_len / total_len);
        danger += sample_segment_danger_s(mask, pair[0], pair[1], seg_dt);
    }
    danger
}

impl Exposure for MaskExposure<'_> {
    fn walk_danger_s(&self, map_id: u32, edge: &WalkEdge) -> f64 {
        if edge.corners.len() < 2 || edge.duration_s <= 0.0 {
            return 0.0;
        }
        let Some(mask) = self.masks.mask(self.data, map_id, &self.profile) else {
            return 0.0;
        };
        let mut total_ground_len = 0.0_f64;
        for pair in edge.corners.windows(2) {
            if pair[0].link_id.is_some() {
                continue;
            }
            let a = pair[0].point;
            let b = pair[1].point;
            let dx = f64::from(b.x) - f64::from(a.x);
            let dy = f64::from(b.y) - f64::from(a.y);
            let dz = f64::from(b.z) - f64::from(a.z);
            total_ground_len += (dx * dx + dy * dy + dz * dz).sqrt();
        }
        if total_ground_len <= 0.0 {
            return 0.0;
        }
        let mut danger = 0.0_f64;
        for pair in edge.corners.windows(2) {
            if pair[0].link_id.is_some() {
                continue;
            }
            let a = [
                f64::from(pair[0].point.x),
                f64::from(pair[0].point.y),
                f64::from(pair[0].point.z),
            ];
            let b = [
                f64::from(pair[1].point.x),
                f64::from(pair[1].point.y),
                f64::from(pair[1].point.z),
            ];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let dz = b[2] - a[2];
            let seg_len = (dx * dx + dy * dy + dz * dz).sqrt();
            let seg_dt = edge.duration_s * (seg_len / total_ground_len);
            danger += sample_segment_danger_s(&mask, a, b, seg_dt);
        }
        danger
    }

    fn point_danger(&self, map_id: u32, point: [f64; 3]) -> u32 {
        let Some(mask) = self.masks.mask(self.data, map_id, &self.profile) else {
            return 0;
        };
        u32::from(mask.is_dangerous_at(point[0], point[1]))
    }
}

/// Converts a `routedata::danger::Faction` into an API [`HubFaction`].
const fn to_hub_faction(faction: Faction) -> HubFaction {
    match faction {
        Faction::Alliance => HubFaction::Alliance,
        Faction::Horde => HubFaction::Horde,
    }
}

/// Returns true when a [`DangerFinding`] represents known danger (`ZoneLevel` or `EnemyHub`).
#[must_use]
pub const fn is_known_danger_finding(finding: &DangerFinding) -> bool {
    matches!(
        finding,
        DangerFinding::ZoneLevel { .. } | DangerFinding::EnemyHub { .. }
    )
}

/// Converts a [`DangerFinding`] into a C5 [`Warning`], attaching `range` and looking up `areaName`.
#[must_use]
pub fn finding_to_warning(
    data: &RouteData,
    finding: DangerFinding,
    range: Option<(u32, u32)>,
) -> Warning {
    let (from_index, to_index) = match range {
        Some((from, to)) => (Some(from), Some(to)),
        None => (None, None),
    };
    match finding {
        DangerFinding::ZoneLevel {
            area_id,
            zone_min_level,
            player_level,
            level_is_estimated,
        } => Warning {
            code: WarningCode::HighLevelZone,
            from_index,
            to_index,
            area_id: Some(area_id),
            area_name: data.area(area_id).map(|area| area.name.clone()),
            zone_min_level: Some(u32::from(zone_min_level)),
            player_level: Some(u32::from(player_level)),
            level_is_estimated: Some(level_is_estimated),
            hub_faction: None,
            gap_ratio: None,
            map_id: None,
        },
        DangerFinding::EnemyHub {
            area_id,
            hub_faction,
        } => Warning {
            code: WarningCode::EnemyHub,
            from_index,
            to_index,
            area_id: Some(area_id),
            area_name: data.area(area_id).map(|area| area.name.clone()),
            zone_min_level: None,
            player_level: None,
            level_is_estimated: None,
            hub_faction: Some(to_hub_faction(hub_faction)),
            gap_ratio: None,
            map_id: None,
        },
        DangerFinding::ZoneLevelUnknown { area_id } => Warning {
            code: WarningCode::ZoneLevelUnknown,
            from_index,
            to_index,
            area_id,
            area_name: area_id
                .and_then(|id| data.area(id))
                .map(|area| area.name.clone()),
            zone_min_level: None,
            player_level: None,
            level_is_estimated: None,
            hub_faction: None,
            gap_ratio: None,
            map_id: None,
        },
    }
}

/// Computes the danger warnings and `(danger_sec, danger_stops)` exposure for one finalized [`Leg`].
///
/// - Ground legs (`Walk`, `Swim`, `Steep`): `danger_along` per map piece, `fromIndex`/`toIndex` from
///   `RouteData::area_at`, and `danger_sec` via `DangerMask` half-interval sampling.
/// - Transport legs (`Flight`, `Boat`, `Zeppelin`, `Tram`, `Portal`, `Crossing`, `Elevator`):
///   `danger_at` at `leg.from` and `leg.to` only (`fromIndex`/`toIndex` are `None`), counting each end
///   point with known danger in `danger_stops`.
/// - Hearthstone legs (`Hearthstone`): `danger_at` at `leg.to` only, counting arrival known danger in
///   `danger_stops`.
#[must_use]
pub fn evaluate_leg_danger(
    data: &RouteData,
    masks: &MaskCache,
    profile: &DangerProfile,
    leg: &Leg,
) -> (Vec<Warning>, f64, u32) {
    match leg.mode {
        LegMode::Walk | LegMode::Swim | LegMode::Steep => {
            evaluate_ground_leg_danger(data, masks, *profile, leg)
        }
        LegMode::Flight
        | LegMode::Boat
        | LegMode::Zeppelin
        | LegMode::Tram
        | LegMode::Portal
        | LegMode::Crossing
        | LegMode::Elevator => evaluate_transport_leg_danger(data, *profile, leg),
        LegMode::Hearthstone => evaluate_hearthstone_leg_danger(data, *profile, leg),
    }
}

/// Evaluates danger warnings and exposure for a ground leg (`Walk`, `Swim`, `Steep`).
fn evaluate_ground_leg_danger(
    data: &RouteData,
    masks: &MaskCache,
    profile: DangerProfile,
    leg: &Leg,
) -> (Vec<Warning>, f64, u32) {
    let mut flattened: Vec<(u32, [f64; 3])> = Vec::new();
    let mut findings: Vec<DangerFinding> = Vec::new();
    let mut seen: BTreeSet<DangerFinding> = BTreeSet::new();

    let mut piece_lengths: Vec<(u32, Vec<[f64; 3]>, f64)> = Vec::new();
    let mut total_len = 0.0_f64;

    for piece in &leg.polyline3d {
        let mut pts: Vec<[f64; 3]> = Vec::with_capacity(piece.coords.len() / 3);
        for chunk in piece.coords.chunks_exact(3) {
            let pt = [chunk[0], chunk[1], chunk[2]];
            pts.push(pt);
            flattened.push((piece.map_id, pt));
        }
        for finding in data.danger_along(piece.map_id, &pts, &profile) {
            if seen.insert(finding) {
                findings.push(finding);
            }
        }
        let mut plen = 0.0_f64;
        for pair in pts.windows(2) {
            let dx = pair[1][0] - pair[0][0];
            let dy = pair[1][1] - pair[0][1];
            let dz = pair[1][2] - pair[0][2];
            plen += (dx * dx + dy * dy + dz * dz).sqrt();
        }
        total_len += plen;
        piece_lengths.push((piece.map_id, pts, plen));
    }

    let warnings = findings
        .into_iter()
        .map(|finding| {
            let area_id = match finding {
                DangerFinding::ZoneLevel { area_id, .. }
                | DangerFinding::EnemyHub { area_id, .. } => Some(area_id),
                DangerFinding::ZoneLevelUnknown { area_id } => area_id,
            };
            let range = area_id.and_then(|target_area| {
                let mut first: Option<u32> = None;
                let mut last: Option<u32> = None;
                for (idx, &(map_id, pt)) in flattened.iter().enumerate() {
                    if data.area_at(map_id, pt[0], pt[1]) == AreaAt::Area(target_area) {
                        let idx_u32 = u32::try_from(idx).unwrap_or(u32::MAX);
                        if first.is_none() {
                            first = Some(idx_u32);
                        }
                        last = Some(idx_u32);
                    }
                }
                first.zip(last)
            });
            finding_to_warning(data, finding, range)
        })
        .collect();

    let mut danger_s = 0.0_f64;
    if leg.duration_sec > 0.0 {
        for (map_id, pts, plen) in &piece_lengths {
            let Some(mask) = masks.mask(data, *map_id, &profile) else {
                continue;
            };
            let piece_dt = if total_len > 0.0 {
                leg.duration_sec * (*plen / total_len)
            } else if piece_lengths.len() == 1 {
                leg.duration_sec
            } else {
                0.0
            };
            danger_s += polyline_danger_s(&mask, pts, piece_dt);
        }
    }

    (warnings, danger_s, 0)
}

/// Evaluates danger warnings and stop exposure for a transport leg at its two endpoints only.
fn evaluate_transport_leg_danger(
    data: &RouteData,
    profile: DangerProfile,
    leg: &Leg,
) -> (Vec<Warning>, f64, u32) {
    let from_findings = data.danger_at(
        leg.from.map_id,
        [leg.from.x, leg.from.y, leg.from.z],
        &profile,
    );
    let to_findings = data.danger_at(leg.to.map_id, [leg.to.x, leg.to.y, leg.to.z], &profile);

    let mut danger_stops = 0_u32;
    if from_findings.iter().any(is_known_danger_finding) {
        danger_stops += 1;
    }
    if to_findings.iter().any(is_known_danger_finding) {
        danger_stops += 1;
    }

    let mut seen: BTreeSet<DangerFinding> = BTreeSet::new();
    let mut warnings = Vec::new();
    for finding in from_findings.into_iter().chain(to_findings) {
        if seen.insert(finding) {
            warnings.push(finding_to_warning(data, finding, None));
        }
    }

    (warnings, 0.0, danger_stops)
}

/// Evaluates danger warnings and stop exposure for a hearthstone leg at its arrival point only.
fn evaluate_hearthstone_leg_danger(
    data: &RouteData,
    profile: DangerProfile,
    leg: &Leg,
) -> (Vec<Warning>, f64, u32) {
    let to_findings = data.danger_at(leg.to.map_id, [leg.to.x, leg.to.y, leg.to.z], &profile);
    let danger_stops = u32::from(to_findings.iter().any(is_known_danger_finding));
    let warnings = to_findings
        .into_iter()
        .map(|finding| finding_to_warning(data, finding, None))
        .collect();
    (warnings, 0.0, danger_stops)
}
