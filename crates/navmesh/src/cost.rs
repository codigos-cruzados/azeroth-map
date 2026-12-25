//! The cost inputs of every query: the [`CostProfile`] of a traveller and the per-region rule.
//!
//! The query filter that applies these rules lives with the queries. This module validates the inputs and keeps them
//! behind crate-private accessors.

use crate::area::{AREAS, AreaSet, SurfaceArea};
use crate::error::NavError;
use crate::frame::WorldPoint;

/// One rule of [`CostProfile::new`] that an input broke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostProblem {
    /// The cost of an included area is finite and below 1.0.
    AreaCostBelowOne(SurfaceArea),
    /// The cost of an included area is not finite.
    AreaCostNotFinite(SurfaceArea),
    /// The excluded set does not contain `Hazard`.
    HazardIncluded,
    /// The reference speed is not finite or not above 0.
    RefSpeedInvalid,
    /// The time of the link with this id is not finite or below 0.
    LinkTimeInvalid(u32),
    /// The link with this id appears more than once.
    DuplicateLink(u32),
    /// The indoor factor is not finite or below 1.0.
    IndoorFactorInvalid,
}

/// The costs of one kind of traveller, validated once and shared by every query that uses it.
#[derive(Clone, Debug)]
pub struct CostProfile {
    /// Cost factor per area id, 0 to 8; entry 0 is unused.
    area_cost: [f32; 9],
    /// Areas no search, snap or escape test may enter.
    excluded: AreaSet,
    /// Ground speed of the profile in yards per second.
    ref_speed_yd_s: f32,
    /// `(link_id, wait_s + ride_s)` sorted by link id.
    link_time_s: Vec<(u32, f32)>,
    /// Multiplier on indoor polygons.
    indoor_factor: f32,
}

impl CostProfile {
    /// Validates the inputs and builds the profile.
    ///
    /// # Arguments
    /// - `area_cost`: indexed by area id 0 to 8; entry 0 is ignored; the cost of every included area is finite and
    ///   `>= 1.0`. The cost of an excluded area is never checked or used.
    /// - `excluded`: areas no search, snap or escape test may enter; it must contain `Hazard`.
    /// - `ref_speed_yd_s`: the ground speed of the profile, finite and `> 0`.
    /// - `link_time_s`: `(link_id, wait_s + ride_s)` for every usable link; each time finite and `>= 0`, ids unique.
    ///   A link absent from this list is refused by every query: stale, unbaked or excluded links are left out.
    /// - `indoor_factor`: multiplier on indoor polygons, finite and `>= 1.0`; 1.0 for an on-foot profile.
    ///
    /// # Errors
    /// `NavError::InvalidCost` listing every broken rule at once: the areas in id order, then the hazard, the speed,
    /// the link times in input order, the duplicate links in id order and the indoor factor.
    pub fn new(
        area_cost: [f32; 9],
        excluded: AreaSet,
        ref_speed_yd_s: f32,
        link_time_s: Vec<(u32, f32)>,
        indoor_factor: f32,
    ) -> Result<Self, NavError> {
        let mut problems = Vec::new();
        for row in &AREAS {
            let area = row.area;
            if excluded.contains(area) {
                continue;
            }
            let cost = area_cost[usize::from(area as u8)];
            if !cost.is_finite() {
                problems.push(CostProblem::AreaCostNotFinite(area));
            } else if cost < 1.0 {
                problems.push(CostProblem::AreaCostBelowOne(area));
            }
        }
        if !excluded.contains(SurfaceArea::Hazard) {
            problems.push(CostProblem::HazardIncluded);
        }
        let is_speed_valid = ref_speed_yd_s.is_finite() && ref_speed_yd_s > 0.0;
        if !is_speed_valid {
            problems.push(CostProblem::RefSpeedInvalid);
        }
        for &(link_id, seconds) in &link_time_s {
            let is_time_valid = seconds.is_finite() && seconds >= 0.0;
            if !is_time_valid {
                problems.push(CostProblem::LinkTimeInvalid(link_id));
            }
        }
        let mut sorted = link_time_s;
        sorted.sort_by_key(|entry| entry.0);
        let mut previous_id: Option<u32> = None;
        let mut reported_id: Option<u32> = None;
        for &(link_id, _) in &sorted {
            let is_duplicate = previous_id == Some(link_id);
            let is_new_report = reported_id != Some(link_id);
            if is_duplicate && is_new_report {
                problems.push(CostProblem::DuplicateLink(link_id));
                reported_id = Some(link_id);
            }
            previous_id = Some(link_id);
        }
        let is_indoor_valid = indoor_factor.is_finite() && indoor_factor >= 1.0;
        if !is_indoor_valid {
            problems.push(CostProblem::IndoorFactorInvalid);
        }
        if !problems.is_empty() {
            return Err(NavError::InvalidCost(problems));
        }
        Ok(Self {
            area_cost,
            excluded,
            ref_speed_yd_s,
            link_time_s: sorted,
            indoor_factor,
        })
    }

    /// Whether no search, snap or escape test may enter `area`.
    pub(crate) fn is_excluded(&self, area: SurfaceArea) -> bool {
        self.excluded.contains(area)
    }

    /// The cost factor of `area`, `None` when the area is excluded.
    pub(crate) fn area_cost(&self, area: SurfaceArea) -> Option<f32> {
        if self.excluded.contains(area) {
            return None;
        }
        self.area_cost.get(usize::from(area as u8)).copied()
    }

    /// The `wait_s + ride_s` of the link `link_id`, `None` when the profile does not list it.
    pub(crate) fn link_time_s(&self, link_id: u32) -> Option<f32> {
        let at = self
            .link_time_s
            .binary_search_by_key(&link_id, |entry| entry.0)
            .ok()?;
        self.link_time_s.get(at).map(|entry| entry.1)
    }

    /// The ground speed of the profile in yards per second.
    pub(crate) fn ref_speed_yd_s(&self) -> f32 {
        self.ref_speed_yd_s
    }

    /// The multiplier on indoor polygons.
    pub(crate) fn indoor_factor(&self) -> f32 {
        self.indoor_factor
    }

    /// Deterministic 64-bit fingerprint of this profile for per-request caches.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |hash: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *hash ^= u64::from(b);
                *hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        };
        for c in self.area_cost {
            mix(&mut h, &c.to_bits().to_le_bytes());
        }
        mix(&mut h, &self.excluded.0.to_le_bytes());
        mix(&mut h, &self.ref_speed_yd_s.to_bits().to_le_bytes());
        mix(&mut h, &self.indoor_factor.to_bits().to_le_bytes());
        for &(link_id, seconds) in &self.link_time_s {
            mix(&mut h, &link_id.to_le_bytes());
            mix(&mut h, &seconds.to_bits().to_le_bytes());
        }
        h
    }
}

/// A multiplier of at least 1.0 on the cost of the polygons of a region; the lower bound keeps the heuristic of the
/// search admissible.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PenaltyFactor(f32);

impl PenaltyFactor {
    /// The factor `factor`, or `None` unless it is finite and `>= 1.0`.
    #[must_use]
    pub fn new(factor: f32) -> Option<Self> {
        let is_valid = factor.is_finite() && factor >= 1.0;
        is_valid.then_some(Self(factor))
    }

    /// The multiplier, finite and `>= 1.0`.
    #[must_use]
    pub fn get(&self) -> f32 {
        self.0
    }
}

/// What a region rule says about a polygon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RegionCost {
    /// No change of cost.
    Free,
    /// The cost of the polygon is multiplied by the factor.
    Penalty(PenaltyFactor),
    /// No query may enter the polygon.
    Blocked,
}

/// A per-region rule of a query, for example a faction or a quest restriction.
pub trait RegionRule {
    /// The rule at `centroid`, the centroid of a polygon in frame F with the height bias corrected. A query calls it
    /// at most twice per polygon visit, so it must run in constant time.
    fn rule(&self, centroid: WorldPoint) -> RegionCost;

    /// Optional `O(1)` classification of an `MCNK` area id for hierarchical (`WHPA`) edge re-weighting.
    ///
    /// Returns `Some(RegionCost)` when this rule can classify an area id directly (for example zone-level or
    /// enemy-hub danger rules), or `None` when the rule is purely spatial.
    fn area_cost(&self, _area_id: u32) -> Option<RegionCost> {
        None
    }

    /// Optional summary of the non-free cost mode applied by [`Self::area_cost`] (`Blocked` or `Penalty`),
    /// or `None` when the rule is purely spatial.
    fn area_mode(&self) -> Option<RegionCost> {
        None
    }

    /// Optional deterministic 64-bit fingerprint identifying this rule for generation-scoped caches.
    fn region_fingerprint(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::CostProfile;
    use crate::area::{AreaSet, SurfaceArea};

    /// A profile with a distinct cost per area, `Hazard` and `Fatigue` excluded and two links.
    fn profile() -> CostProfile {
        let costs = [0.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        let excluded = AreaSet::default()
            .with(SurfaceArea::Hazard)
            .with(SurfaceArea::Fatigue);
        CostProfile::new(costs, excluded, 7.0, vec![(30, 4.5), (10, 1.5)], 2.0).unwrap()
    }

    #[test]
    fn the_accessors_return_what_the_profile_was_built_with() {
        let built = profile();
        assert_eq!(built.area_cost(SurfaceArea::Ground), Some(10.0));
        assert_eq!(built.area_cost(SurfaceArea::Elevator), Some(8.0));
        assert!((built.ref_speed_yd_s() - 7.0).abs() < f32::EPSILON);
        assert!((built.indoor_factor() - 2.0).abs() < f32::EPSILON);
    }

    #[test]
    fn an_excluded_area_has_no_cost() {
        let built = profile();
        assert!(built.is_excluded(SurfaceArea::Hazard));
        assert!(built.is_excluded(SurfaceArea::Fatigue));
        assert!(!built.is_excluded(SurfaceArea::Ground));
        assert_eq!(built.area_cost(SurfaceArea::Hazard), None);
        assert_eq!(built.area_cost(SurfaceArea::Fatigue), None);
    }

    #[test]
    fn only_the_listed_links_have_a_time() {
        let built = profile();
        assert_eq!(built.link_time_s(10), Some(1.5));
        assert_eq!(built.link_time_s(30), Some(4.5));
        assert_eq!(built.link_time_s(20), None);
    }

    #[test]
    fn fingerprint_distinguishes_profiles_and_default_area_methods_are_none() {
        use super::{RegionCost, RegionRule};
        use crate::frame::WorldPoint;

        struct SpatialOnly;
        impl RegionRule for SpatialOnly {
            fn rule(&self, _centroid: WorldPoint) -> RegionCost {
                RegionCost::Free
            }
        }

        let base = profile();
        let faster = CostProfile::new(
            [0.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0],
            AreaSet::default()
                .with(SurfaceArea::Hazard)
                .with(SurfaceArea::Fatigue),
            14.0,
            vec![(30, 4.5), (10, 1.5)],
            2.0,
        )
        .unwrap();
        assert_eq!(base.fingerprint(), profile().fingerprint());
        assert_ne!(base.fingerprint(), faster.fingerprint());
        assert_eq!(SpatialOnly.area_cost(1), None);
        assert_eq!(SpatialOnly.area_mode(), None);
    }
}
