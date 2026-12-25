//! Cost model in seconds, area-table mapping, exclusions and corner-based walk durations.
//!
//! All speeds come from `routedata::settings`; the router holds no speed constants of its own.

use std::collections::BTreeMap;

use navmesh::{AREAS, AreaSet, CostProfile, DefaultCost, NavError, SurfaceArea, WorldPoint};
use routedata::curated::{CuratedConstants, Estimated};
use routedata::settings::{
    MovementMode, STEEP_FACTOR, SWIM_SPEED_YD_S, SettingsError, ground_speed,
    ground_speed_is_estimated, run_speed,
};

use crate::model::{ResolvedOptions, ResolvedProfile};
use crate::oracle::Corner;

/// Whether `SurfaceArea::Impassable` (A5) is included in walkable queries.
/// Lead check LC10 may flip this constant.
pub const INCLUDE_IMPASSABLE: bool = false;

/// A usable elevator link of the join: `(link_id, wait_s + ride_s)` and its estimate flag.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsableLink {
    /// Stable off-mesh link id.
    pub link_id: u32,
    /// Total time (`wait_s + ride_s`) in seconds.
    pub time_s: f64,
    /// True when either wait or ride time is an estimate.
    pub is_estimated: bool,
}

/// Danger key of a region mode; `faction_mask` is `0x1` for Alliance and `0x2` for Horde.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DangerKey {
    /// Player faction bitmask (`0x1` Alliance, `0x2` Horde).
    pub faction_mask: u8,
    /// Player level.
    pub level: u16,
    /// Whether enemy-faction hubs count as danger.
    pub enemy_hub_warnings: bool,
}

/// Region mode included in a [`CostKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionKey {
    /// No region rule (used by `fastest`, `cheapest` and `groundOnly`).
    None,
    /// Danger cells blocked (first pass of `safer`).
    Blocked(DangerKey),
    /// Danger cells penalized (fallback pass of `safer`).
    Penalty(DangerKey),
}

/// Hashable cache key of a cost model: ground speed bits, excluded areas, indoor factor bits and region mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CostKey {
    ground_speed_bits: u64,
    excluded: u16,
    indoor_factor_bits: u32,
    region: RegionKey,
}

/// Errors returned when constructing a [`CostModel`].
#[derive(Debug, thiserror::Error)]
pub enum CostError {
    /// Speed bonus validation failed in `routedata::settings`.
    #[error("invalid speed settings: {0}")]
    Settings(#[from] SettingsError),
    /// `navmesh::CostProfile::new` rejected the constructed profile.
    #[error("invalid navmesh cost profile: {0}")]
    Nav(#[from] NavError),
}

/// Computes the excluded [`AreaSet`] from `AREAS` and the steep/impassable flags.
///
/// Every area with `default_excluded == true` is excluded, except `Impassable` when `include_impassable` is
/// true. `Hazard` is always excluded. `Steep` is excluded when `avoid_steep` is true.
#[must_use]
pub fn excluded_areas(avoid_steep: bool, include_impassable: bool) -> AreaSet {
    let mut set = AreaSet::default();
    for row in &AREAS {
        let should_exclude = if row.area == SurfaceArea::Impassable {
            !include_impassable
        } else {
            row.default_excluded
        };
        if should_exclude {
            set = set.with(row.area);
        }
    }
    if avoid_steep {
        set = set.with(SurfaceArea::Steep);
    }
    set.with(SurfaceArea::Hazard)
}

/// Computes the 9-entry area cost table from `AREAS` and `ground_speed_yd_s`.
fn build_area_cost(ground_speed_yd_s: f64) -> [f32; 9] {
    let mut costs = [1.0_f32; 9];
    let swim_ratio = (ground_speed_yd_s / SWIM_SPEED_YD_S).max(1.0);
    for row in &AREAS {
        let index = usize::from(row.area as u8);
        let value = match row.default_cost {
            DefaultCost::Fixed(fixed) => fixed,
            DefaultCost::GroundOverSwim => {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "area cost factor fits in f32 without overflow"
                )]
                let factor = swim_ratio as f32;
                factor
            }
            DefaultCost::SteepFactor => {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "STEEP_FACTOR (1.5) is exact in f32"
                )]
                let factor = STEEP_FACTOR as f32;
                factor
            }
            DefaultCost::NotApplicable => 1.0,
        };
        costs[index] = value;
    }
    costs
}

/// Returns true when `area` is a swimming surface.
fn is_swim_area(area: SurfaceArea) -> bool {
    matches!(area, SurfaceArea::DeepWater | SurfaceArea::Fatigue)
}

/// The request's cost model: speeds, area costs, excluded areas, indoor factor, usable links and curated
/// constants.
#[derive(Clone, Debug)]
pub struct CostModel {
    cost_profile: CostProfile,
    area_cost: [f32; 9],
    excluded: AreaSet,
    ground_speed_yd_s: f64,
    ground_speed_estimated: bool,
    indoor_factor: f32,
    is_mounted: bool,
    remount_s: Estimated,
    usable_links: BTreeMap<u32, (f64, bool)>,
}

impl CostModel {
    /// Builds a cost model for a validated request profile and options.
    ///
    /// Sets [`Self::indoor_factor`] to `1.0` for `MovementMode::Walk` and
    /// `max(1.0, ground_speed / run_speed)` for `MovementMode::Mount60` and
    /// `MovementMode::Mount100`, so indoor polygons are priced and timed at the on-foot run speed
    /// while keeping the lower-bound heuristic admissible.
    ///
    /// # Arguments
    /// - `profile`: validated movement mode and speed bonus.
    /// - `options`: validated routing options (`avoid_steep`).
    /// - `constants`: curated timing constants (`remount_s`).
    /// - `usable_links`: elevator links usable on the current nav/data join.
    ///
    /// # Errors
    /// - [`CostError::Settings`] when `profile.speed_bonus_pct` exceeds 100.
    /// - [`CostError::Nav`] when `CostProfile::new` rejects the profile (for example duplicate or negative
    ///   link times).
    pub fn new(
        profile: &ResolvedProfile,
        options: &ResolvedOptions,
        constants: &CuratedConstants,
        usable_links: &[UsableLink],
    ) -> Result<Self, CostError> {
        Self::build(
            profile.movement_mode,
            profile.speed_bonus_pct,
            options.avoid_steep,
            constants,
            usable_links,
        )
    }

    /// Builds the default walk model (`MovementMode::Walk`, 0% bonus, default exclusions) used to snap
    /// terminals.
    ///
    /// # Errors
    /// - [`CostError::Settings`] if speed validation fails.
    /// - [`CostError::Nav`] if `CostProfile::new` rejects the links.
    pub fn for_terminals(
        constants: &CuratedConstants,
        usable_links: &[UsableLink],
    ) -> Result<Self, CostError> {
        Self::build(MovementMode::Walk, 0, false, constants, usable_links)
    }

    /// Shared constructor for [`CostModel::new`] and [`CostModel::for_terminals`].
    fn build(
        mode: MovementMode,
        speed_bonus_pct: u8,
        avoid_steep: bool,
        constants: &CuratedConstants,
        usable_links: &[UsableLink],
    ) -> Result<Self, CostError> {
        let speed = ground_speed(mode, speed_bonus_pct)?;
        let speed_estimated = ground_speed_is_estimated(mode);
        let excluded = excluded_areas(avoid_steep, INCLUDE_IMPASSABLE);
        let area_cost = build_area_cost(speed);
        let indoor_factor = match mode {
            MovementMode::Walk => 1.0_f32,
            MovementMode::Mount60 | MovementMode::Mount100 => {
                let walk_speed = run_speed(speed_bonus_pct)?;
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "indoor factor is a small ratio (>= 1.0) that fits cleanly in f32"
                )]
                let factor = (speed / walk_speed).max(1.0) as f32;
                factor
            }
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "ground speed and link times fit cleanly in f32 for Detour costs"
        )]
        let link_time_s: Vec<(u32, f32)> = usable_links
            .iter()
            .map(|link| (link.link_id, link.time_s as f32))
            .collect();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "ground speed fits cleanly in f32 for Detour costs"
        )]
        let cost_profile = CostProfile::new(
            area_cost,
            excluded,
            speed as f32,
            link_time_s,
            indoor_factor,
        )?;
        let mut links_map = BTreeMap::new();
        for link in usable_links {
            links_map.insert(link.link_id, (link.time_s, link.is_estimated));
        }
        let is_mounted = !matches!(mode, MovementMode::Walk);
        Ok(Self {
            cost_profile,
            area_cost,
            excluded,
            ground_speed_yd_s: speed,
            ground_speed_estimated: speed_estimated,
            indoor_factor,
            is_mounted,
            remount_s: constants.remount_s.clone(),
            usable_links: links_map,
        })
    }

    /// Returns the validated [`CostProfile`] passed to navmesh queries.
    #[must_use]
    pub fn cost_profile(&self) -> &CostProfile {
        &self.cost_profile
    }

    /// Builds the hashable [`CostKey`] for this model combined with `region`.
    #[must_use]
    pub fn key(&self, region: RegionKey) -> CostKey {
        CostKey {
            ground_speed_bits: self.ground_speed_yd_s.to_bits(),
            excluded: self.excluded.0,
            indoor_factor_bits: self.indoor_factor.to_bits(),
            region,
        }
    }

    /// Returns the ground speed in yards per second.
    #[must_use]
    pub fn ground_speed(&self) -> f64 {
        self.ground_speed_yd_s
    }

    /// Returns the indoor cost and duration multiplier (`>= 1.0`).
    ///
    /// Equals `1.0` for `MovementMode::Walk`, and `max(1.0, ground_speed / run_speed)` for mounted
    /// profiles so indoor segments are priced and timed at the on-foot run speed.
    #[must_use]
    pub fn indoor_factor(&self) -> f32 {
        self.indoor_factor
    }

    /// Returns the 9-entry area cost factor table (index 0 is 1.0 and ignored).
    #[must_use]
    pub fn area_cost(&self) -> [f32; 9] {
        self.area_cost
    }

    /// Returns the excluded area set.
    #[must_use]
    pub fn excluded(&self) -> AreaSet {
        self.excluded
    }

    /// Returns a fingerprint of mounted remount timing (`remount_s` bits when mounted, `0` when
    /// on foot) so cross-request portal caches invalidate if curated `remount_s` changes without a
    /// navmesh rebuild.
    #[must_use]
    pub(crate) fn remount_fingerprint(&self) -> u64 {
        if self.is_mounted {
            self.remount_s.value.to_bits() ^ 0x9e37_79b9_7f4a_7c15
        } else {
            0
        }
    }

    /// Computes per-segment `(duration_s, is_estimated)` for each consecutive pair of `corners`.
    ///
    /// Segment `i` runs from `corners[i]` to `corners[i + 1]` using the area, indoor flag and link id
    /// of `corners[i]`. A link segment takes its usable link time (`wait_s + ride_s`) and ignores
    /// [`Self::indoor_factor`]. A non-link segment takes
    /// `length_3d * area_cost[area] * (if indoor { indoor_factor } else { 1.0 }) / ground_speed`.
    /// For mounted profiles, `remount_s` is added to the last swimming segment of every swimming run
    /// that exits onto land or onto a link.
    ///
    /// Returns an empty vector when `corners.len() < 2`.
    #[must_use]
    pub fn walk_segment_durations(&self, corners: &[Corner]) -> Vec<(f64, bool)> {
        if corners.len() < 2 {
            return Vec::new();
        }
        let seg_count = corners.len() - 1;
        let mut segments = vec![(0.0_f64, false); seg_count];
        let mut last_swim_seg: Option<usize> = None;

        for (i, pair) in corners.windows(2).enumerate() {
            let from = &pair[0];
            let to = &pair[1];
            if let Some(link_id) = from.link_id {
                if let Some(swim_idx) = last_swim_seg.take() {
                    if self.is_mounted {
                        segments[swim_idx].0 += self.remount_s.value;
                        segments[swim_idx].1 |= self.remount_s.is_estimated;
                    }
                }
                if let Some(&(time_s, link_estimated)) = self.usable_links.get(&link_id) {
                    segments[i] = (time_s, link_estimated);
                } else {
                    let length_3d = distance_3d(from.point, to.point);
                    segments[i] = (
                        length_3d / self.ground_speed_yd_s,
                        self.ground_speed_estimated,
                    );
                }
            } else {
                let seg_is_swim = is_swim_area(from.area);
                if seg_is_swim {
                    last_swim_seg = Some(i);
                } else if let Some(swim_idx) = last_swim_seg.take() {
                    if self.is_mounted {
                        segments[swim_idx].0 += self.remount_s.value;
                        segments[swim_idx].1 |= self.remount_s.is_estimated;
                    }
                }
                let length_3d = distance_3d(from.point, to.point);
                let area_factor = f64::from(self.area_cost[usize::from(from.area as u8)]);
                let indoor = if from.indoor {
                    f64::from(self.indoor_factor)
                } else {
                    1.0
                };
                let duration_s = length_3d * area_factor * indoor / self.ground_speed_yd_s;
                let is_estimated = self.ground_speed_estimated || from.area == SurfaceArea::Steep;
                segments[i] = (duration_s, is_estimated);
            }
        }

        if let Some(swim_idx) = last_swim_seg {
            let ends_on_land = corners.last().is_some_and(|last| !is_swim_area(last.area));
            if ends_on_land && self.is_mounted {
                segments[swim_idx].0 += self.remount_s.value;
                segments[swim_idx].1 |= self.remount_s.is_estimated;
            }
        }

        segments
    }

    /// Computes a walk edge's duration in seconds and its estimate flag directly from its `corners`.
    ///
    /// Sums the per-segment durations and ORs the estimate flags returned by
    /// [`Self::walk_segment_durations`]. Returns `(0.0, false)` when `corners.len() < 2`.
    #[must_use]
    pub fn walk_duration(&self, corners: &[Corner]) -> (f64, bool) {
        let mut total_s = 0.0_f64;
        let mut estimated = false;
        for (seg_s, seg_est) in self.walk_segment_durations(corners) {
            total_s += seg_s;
            estimated |= seg_est;
        }
        (total_s, estimated)
    }

    /// Admissible lower bound on walk time in seconds between two points on the same map:
    /// `horizontalDistance(from, to) / groundSpeed`.
    #[must_use]
    pub fn lower_bound_s(&self, from: WorldPoint, to: WorldPoint) -> f64 {
        let dx = f64::from(to.x) - f64::from(from.x);
        let dy = f64::from(to.y) - f64::from(from.y);
        dx.hypot(dy) / self.ground_speed_yd_s
    }
}

/// 3D Euclidean distance in yards between two world points.
fn distance_3d(a: WorldPoint, b: WorldPoint) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    let dz = f64::from(b.z) - f64::from(a.z);
    (dx * dx + dy * dy + dz * dz).sqrt()
}
