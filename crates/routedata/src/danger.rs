//! Danger checks on the route data: zones above the player's level and enemy hubs.
//!
//! A route never gets blocked by danger; the functions only report what a leg crosses. The position of a point
//! is read from the area grid of its map, one cell per terrain chunk (33.33 yd), so zone edges are approximate to
//! one chunk. The `z` coordinate is ignored.

use std::collections::BTreeSet;

use crate::curated::HubFaction;
use crate::data::RouteData;
use crate::grid::{CHUNK_YD, HALF_MAP_YD, NO_ADT};
use crate::settings::LEVEL_MARGIN;

/// Chunks along one edge of an ADT tile.
const CHUNKS_PER_ADT: u32 = 16;

/// A faction of the player or of a hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Faction {
    /// The Alliance.
    Alliance,
    /// The Horde.
    Horde,
}

/// Who walks the route and what to report for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DangerProfile {
    /// Faction of the player; the hubs of the other faction are enemy hubs.
    pub faction: Faction,
    /// Level of the player.
    pub level: u16,
    /// Whether enemy hubs are reported.
    pub enemy_hub_warnings: bool,
}

/// One thing a route crosses that deserves a warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DangerFinding {
    /// A zone whose lowest level is more than [`LEVEL_MARGIN`] above the player's level.
    ZoneLevel {
        /// The zone.
        area_id: u32,
        /// Lowest level of the zone.
        zone_min_level: u8,
        /// Level of the player.
        player_level: u16,
        /// Whether the level of the zone is an estimate.
        level_is_estimated: bool,
    },
    /// A hub of the other faction.
    EnemyHub {
        /// The hub area.
        area_id: u32,
        /// Faction of the hub.
        hub_faction: Faction,
    },
    /// A place whose level is unknown: no grid or no ADT there (`None`), an area the snapshot does not know, or
    /// an area with no level.
    ZoneLevelUnknown {
        /// The area, `None` when the position has none.
        area_id: Option<u32>,
    },
}

/// The cells of one map where [`DangerFinding::ZoneLevel`] or [`DangerFinding::EnemyHub`] applies, one bit per
/// cell. Cells with an unknown level are not marked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DangerMask {
    /// Map of the grid.
    map_id: u32,
    /// West ADT column of the box.
    adt_min_x: u8,
    /// North ADT row of the box.
    adt_min_y: u8,
    /// Width of the box in cells.
    cols: u32,
    /// Height of the box in cells.
    rows: u32,
    /// One bit per cell, row-major from the north-west cell.
    bits: Vec<u64>,
    /// Sorted unique area ids with known danger for this profile.
    dangerous_areas: Vec<u32>,
}

/// Returns the faction of a hub faction.
const fn faction_of(hub: HubFaction) -> Faction {
    match hub {
        HubFaction::Alliance => Faction::Alliance,
        HubFaction::Horde => Faction::Horde,
    }
}

/// Findings in first-seen order, each once.
#[derive(Default)]
struct Findings {
    /// The findings in the order first seen.
    list: Vec<DangerFinding>,
    /// The same findings, for the lookup.
    seen: BTreeSet<DangerFinding>,
}

impl Findings {
    /// Adds a finding unless it is already there.
    fn add(&mut self, finding: DangerFinding) {
        if self.seen.insert(finding) {
            self.list.push(finding);
        }
    }
}

/// Returns whether a finding is known danger, the kind the mask holds.
const fn is_known_danger(finding: &DangerFinding) -> bool {
    matches!(
        finding,
        DangerFinding::ZoneLevel { .. } | DangerFinding::EnemyHub { .. }
    )
}

impl RouteData {
    /// Returns the findings of one area id from a grid cell: the level finding first, then the hub finding.
    /// Area 0 and an id the snapshot lacks give `ZoneLevelUnknown`; a sanctuary is never an enemy hub.
    fn area_findings(&self, area_id: u32, profile: DangerProfile) -> Vec<DangerFinding> {
        let known = if area_id == 0 {
            None
        } else {
            self.area(area_id)
        };
        let Some(area) = known else {
            return vec![DangerFinding::ZoneLevelUnknown {
                area_id: Some(area_id),
            }];
        };
        let mut findings = Vec::new();
        match area.min_level {
            None => findings.push(DangerFinding::ZoneLevelUnknown {
                area_id: Some(area_id),
            }),
            Some(zone_min_level) => {
                let limit = profile.level.saturating_add(LEVEL_MARGIN);
                if u16::from(zone_min_level) > limit {
                    findings.push(DangerFinding::ZoneLevel {
                        area_id,
                        zone_min_level,
                        player_level: profile.level,
                        level_is_estimated: area.level_is_estimated,
                    });
                }
            }
        }
        let hub_faction = area.hub_faction.map(faction_of);
        let is_enemy = hub_faction.is_some_and(|faction| faction != profile.faction);
        if profile.enemy_hub_warnings && !area.is_sanctuary && is_enemy {
            if let Some(faction) = hub_faction {
                findings.push(DangerFinding::EnemyHub {
                    area_id,
                    hub_faction: faction,
                });
            }
        }
        findings
    }

    /// Adds the findings of a grid cell value, a `NO_ADT` cell giving `ZoneLevelUnknown { None }`.
    fn add_cell(&self, value: u32, profile: DangerProfile, findings: &mut Findings) {
        if value == NO_ADT {
            findings.add(DangerFinding::ZoneLevelUnknown { area_id: None });
            return;
        }
        for finding in self.area_findings(value, profile) {
            findings.add(finding);
        }
    }

    /// Returns what a polyline of `map_id` crosses: every chunk cell each segment crosses, one finding per kind
    /// and area, in the order first seen along the path. `z` is ignored. A polyline with no point gives no
    /// finding and one with a single point gives [`RouteData::danger_at`] of it. A map with no grid gives one
    /// `ZoneLevelUnknown { area_id: None }`. The cell of every vertex counts, so a vertex outside the grid box
    /// (or not finite) adds one `ZoneLevelUnknown { area_id: None }` at its place in the order.
    #[must_use]
    pub fn danger_along(
        &self,
        map_id: u32,
        points: &[[f64; 3]],
        profile: &DangerProfile,
    ) -> Vec<DangerFinding> {
        if points.is_empty() {
            return Vec::new();
        }
        let Some(grid) = self.grid(map_id) else {
            return vec![DangerFinding::ZoneLevelUnknown { area_id: None }];
        };
        if let [only] = points {
            return self.danger_at(map_id, *only, profile);
        }
        let mut findings = Findings::default();
        for (index, point) in points.iter().enumerate() {
            match grid.cell_at(point[0], point[1]) {
                Some(cell) => self.add_cell(cell.value, *profile, &mut findings),
                None => findings.add(DangerFinding::ZoneLevelUnknown { area_id: None }),
            }
            if let Some(next) = points.get(index + 1) {
                let cells = grid.cells_along([point[0], point[1]], [next[0], next[1]]);
                for cell in cells {
                    self.add_cell(cell.value, *profile, &mut findings);
                }
            }
        }
        findings.list
    }

    /// Returns the findings of the cell holding `point` (`z` ignored); `ZoneLevelUnknown { area_id: None }` when
    /// the map has no grid, the point is outside its box or the cell has no ADT.
    #[must_use]
    pub fn danger_at(
        &self,
        map_id: u32,
        point: [f64; 3],
        profile: &DangerProfile,
    ) -> Vec<DangerFinding> {
        let mut findings = Findings::default();
        let cell = self
            .grid(map_id)
            .and_then(|grid| grid.cell_at(point[0], point[1]));
        match cell {
            Some(found) => self.add_cell(found.value, *profile, &mut findings),
            None => findings.add(DangerFinding::ZoneLevelUnknown { area_id: None }),
        }
        findings.list
    }

    /// Returns the cells of `map_id` with a [`DangerFinding::ZoneLevel`] or [`DangerFinding::EnemyHub`] for the
    /// profile, or `None` when the map has no grid.
    #[must_use]
    pub fn danger_mask(&self, map_id: u32, profile: &DangerProfile) -> Option<DangerMask> {
        let grid = self.grid(map_id)?;
        let mut dangerous: Vec<u32> = self
            .snapshot
            .areas
            .iter()
            .filter(|area| area.id != NO_ADT)
            .filter(|area| {
                let findings = self.area_findings(area.id, *profile);
                findings.iter().any(is_known_danger)
            })
            .map(|area| area.id)
            .collect();
        dangerous.sort_unstable();
        let cols = grid.cols();
        let rows = grid.rows();
        let cell_count = usize::try_from(grid.cell_count()).unwrap_or(0);
        let mut bits = vec![0_u64; cell_count.div_ceil(64)];
        let mut last: Option<(u32, bool)> = None;
        let mut index = 0_usize;
        for row in 0..rows {
            for col in 0..cols {
                let value = grid.cell(col, row).unwrap_or(NO_ADT);
                let is_dangerous = match last {
                    Some((previous, answer)) if previous == value => answer,
                    _ => dangerous.binary_search(&value).is_ok(),
                };
                last = Some((value, is_dangerous));
                if is_dangerous {
                    bits[index / 64] |= 1 << (index % 64);
                }
                index += 1;
            }
        }
        Some(DangerMask {
            map_id,
            adt_min_x: grid.adt_min_x(),
            adt_min_y: grid.adt_min_y(),
            cols,
            rows,
            bits,
            dangerous_areas: dangerous,
        })
    }
}

impl DangerMask {
    /// Returns the map the mask is of.
    #[must_use]
    pub fn map_id(&self) -> u32 {
        self.map_id
    }

    /// Returns the global chunk column of the west edge of the box.
    fn origin_col(&self) -> f64 {
        f64::from(u32::from(self.adt_min_x) * CHUNKS_PER_ADT)
    }

    /// Returns the global chunk row of the north edge of the box.
    fn origin_row(&self) -> f64 {
        f64::from(u32::from(self.adt_min_y) * CHUNKS_PER_ADT)
    }

    /// Returns whether the cell at `(col, row)` is marked; `false` outside the box.
    fn bit(&self, col: u32, row: u32) -> bool {
        if col >= self.cols || row >= self.rows {
            return false;
        }
        let index = usize::try_from(row).unwrap_or(0) * usize::try_from(self.cols).unwrap_or(0)
            + usize::try_from(col).unwrap_or(0);
        self.bits
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    /// Returns whether the world position `(x, y)` lies in a marked cell; `false` outside the box and for a
    /// position that is not finite.
    #[must_use]
    pub fn is_dangerous_at(&self, x: f64, y: f64) -> bool {
        let col = ((HALF_MAP_YD - y) / CHUNK_YD).floor() - self.origin_col();
        let row = ((HALF_MAP_YD - x) / CHUNK_YD).floor() - self.origin_row();
        let is_inside =
            col >= 0.0 && col < f64::from(self.cols) && row >= 0.0 && row < f64::from(self.rows);
        if !is_inside {
            return false;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "both values are whole numbers inside the box, checked above"
        )]
        let (col, row) = (col as u32, row as u32);
        self.bit(col, row)
    }

    /// Returns the marked cells as boxes `[x_min, y_min, x_max, y_max]`: one box per run of marked cells in a
    /// cell row, rows from north to south and runs from west to east.
    #[must_use]
    pub fn rects(&self) -> Vec<[f64; 4]> {
        let mut rects = Vec::new();
        for row in 0..self.rows {
            let x_max = HALF_MAP_YD - (f64::from(row) + self.origin_row()) * CHUNK_YD;
            let mut run_start: Option<u32> = None;
            for col in 0..=self.cols {
                let is_marked = self.bit(col, row);
                match (run_start, is_marked) {
                    (None, true) => run_start = Some(col),
                    (Some(first), false) => {
                        let y_max = HALF_MAP_YD - (f64::from(first) + self.origin_col()) * CHUNK_YD;
                        let y_min = HALF_MAP_YD - (f64::from(col) + self.origin_col()) * CHUNK_YD;
                        rects.push([x_max - CHUNK_YD, y_min, x_max, y_max]);
                        run_start = None;
                    }
                    _ => {}
                }
            }
        }
        rects
    }

    /// Returns the number of marked cells.
    #[must_use]
    pub fn count(&self) -> u32 {
        let total: u32 = self.bits.iter().map(|word| word.count_ones()).sum();
        total
    }

    /// Returns whether `area_id` is marked as known danger for this mask's profile.
    #[must_use]
    pub fn is_area_dangerous(&self, area_id: u32) -> bool {
        self.dangerous_areas.binary_search(&area_id).is_ok()
    }

    /// Deterministic 64-bit fingerprint of this mask's dangerous area set and map id.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        mix(&mut hash, &self.map_id.to_le_bytes());
        mix(&mut hash, &self.count().to_le_bytes());
        for &area_id in &self.dangerous_areas {
            mix(&mut hash, &area_id.to_le_bytes());
        }
        hash
    }
}

#[cfg(test)]
mod tests {
    use super::{DangerProfile, Faction};
    use crate::data::RouteData;
    use crate::grid::AreaGrid;
    use crate::index::{AreaFileRef, FileRef, RouteIndex, hex16, hex64};
    use crate::settings::LevelSource;
    use crate::snapshot::{Area, HubSource, Snapshot};

    #[test]
    fn danger_mask_reports_dangerous_areas_in_o1() {
        let mut snapshot =
            Snapshot::parse(include_str!("../tests/fixtures/snapshot.example.json").as_bytes())
                .expect("snapshot fixture");
        snapshot.areas = vec![
            Area {
                id: 100,
                map_id: 0,
                parent_id: 0,
                name: "Safe".to_owned(),
                faction_group_mask: 0,
                flags: [0, 0],
                min_level: Some(1),
                max_level: Some(10),
                level_source: Some(LevelSource::Curated),
                level_is_estimated: false,
                level_from_area_id: None,
                hub_faction: None,
                hub_source: HubSource::None,
                hub_from_area_id: None,
                is_sanctuary: false,
            },
            Area {
                id: 200,
                map_id: 0,
                parent_id: 0,
                name: "High".to_owned(),
                faction_group_mask: 0,
                flags: [0, 0],
                min_level: Some(50),
                max_level: Some(60),
                level_source: Some(LevelSource::Curated),
                level_is_estimated: false,
                level_from_area_id: None,
                hub_faction: None,
                hub_source: HubSource::None,
                hub_from_area_id: None,
                is_sanctuary: false,
            },
        ];
        let mut grid = AreaGrid::new(0, 32, 32, 1, 1).expect("grid");
        grid.set_adt(32, 32, &[200; 256]).expect("set_adt");
        let grid_bytes = grid.encode();
        let sha_dummy = hex64(&[0u8; 32]);
        let index = RouteIndex {
            generation: hex16(&[0u8; 32]),
            build: snapshot.build.clone(),
            curated_version: snapshot.curated_version,
            curated_revision: snapshot.curated_revision,
            snapshot: FileRef {
                file: "snapshot-0000000000000000.json".to_owned(),
                bytes: 128,
                sha256: sha_dummy.clone(),
            },
            areas: vec![AreaFileRef {
                map_id: 0,
                file: "areas/0-0000000000000000.warg".to_owned(),
                bytes: u64::try_from(grid_bytes.len()).expect("len"),
                sha256: sha_dummy,
                cells: 256,
            }],
        };
        let data = RouteData::assemble(index, snapshot, vec![grid]).expect("assemble");
        let mask = data
            .danger_mask(
                0,
                &DangerProfile {
                    faction: Faction::Alliance,
                    level: 10,
                    enemy_hub_warnings: true,
                },
            )
            .expect("mask");
        assert!(!mask.is_area_dangerous(100));
        assert!(mask.is_area_dangerous(200));
    }
}
