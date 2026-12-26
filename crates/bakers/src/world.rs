//! World layout: every continent's ADTs on one shared plane of 128 x 128 ADTs.
//!
//! The client gives each continent its own 64 x 64 ADT grid. The layout table below is the project's own: it places
//! each map's ADT `(x, y)` on world cell `(x + world_x, y + world_y)`. [`validate_layout`] refuses any table whose
//! footprints overlap or leave the grid, so an import fails instead of drawing one continent over another.
//! Footprints are the ADT bounds of each map in client build 1.60.1.71139.

use crate::error::EncodeError;

/// Side of the shared world grid, in ADTs.
pub const WORLD_SIZE_ADT: i32 = 128;

/// Inclusive ADT bounds of one map, in the map's own numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footprint {
    /// Smallest ADT column.
    pub min_x: i32,
    /// Largest ADT column (inclusive).
    pub max_x: i32,
    /// Smallest ADT row.
    pub min_y: i32,
    /// Largest ADT row (inclusive).
    pub max_y: i32,
}

impl Footprint {
    /// Tells whether ADT `(x, y)` lies inside the footprint.
    ///
    /// # Arguments
    ///
    /// * `x` - ADT column in the map's own numbering.
    /// * `y` - ADT row in the map's own numbering.
    ///
    /// # Returns
    ///
    /// True when both bounds include the ADT.
    #[must_use]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.min_x..=self.max_x).contains(&x) && (self.min_y..=self.max_y).contains(&y)
    }
}

/// ADTs of a map that are skipped on import because they are debug, cut content or empty void.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclusion {
    /// No ADT is excluded.
    None,
    /// Isla de Gillijim on map 0: ADTs 25..=27 by 56..=57.
    GillijimIsland,
    /// GM Island on map 1: ADTs 0..=2 by 0..=2.
    GmIsland,
    /// The void border of Isla Zephras on map 2991: the 9 x 8 box except the 5 x 6 landmass at 27..=31 by 23..=28.
    ZephrasVoidBorder,
}

impl Exclusion {
    /// Tells whether an ADT is excluded from the import.
    ///
    /// # Arguments
    ///
    /// * `x` - ADT column in the map's own numbering.
    /// * `y` - ADT row in the map's own numbering.
    ///
    /// # Returns
    ///
    /// True when the ADT must be skipped.
    #[must_use]
    pub fn excludes(self, x: i32, y: i32) -> bool {
        match self {
            Self::None => false,
            Self::GillijimIsland => (25..=27).contains(&x) && (56..=57).contains(&y),
            Self::GmIsland => (0..=2).contains(&x) && (0..=2).contains(&y),
            Self::ZephrasVoidBorder => {
                (25..=33).contains(&x)
                    && (22..=29).contains(&y)
                    && !((27..=31).contains(&x) && (23..=28).contains(&y))
            }
        }
    }
}

/// Where one map sits on the world grid, and its import options.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Client map id.
    pub map_id: u32,
    /// Internal name used in the client path, for example `azeroth`.
    pub internal_name: &'static str,
    /// World column of the map's ADT (0, 0).
    pub world_x: i32,
    /// World row of the map's ADT (0, 0).
    pub world_y: i32,
    /// The map's recorded ADT bounds in its own numbering.
    pub footprint: Footprint,
    /// ADTs skipped on import.
    pub exclusion: Exclusion,
    /// Minimum terrain altitude in yards; pixels below it are masked out. Used by Zephras only.
    pub min_terrain_z: Option<f64>,
    /// Luminance smoothstep range `(low, high)` for fading the dark MCCV rim. Used by Zephras only.
    pub mccv_void_fade: Option<(f64, f64)>,
}

impl Placement {
    /// Returns the rectangle of world cells the footprint covers, inclusive on both ends.
    ///
    /// # Returns
    ///
    /// `(min_x, max_x, min_y, max_y)` in world cells.
    #[must_use]
    pub fn world_rect(&self) -> (i32, i32, i32, i32) {
        (
            self.footprint.min_x + self.world_x,
            self.footprint.max_x + self.world_x,
            self.footprint.min_y + self.world_y,
            self.footprint.max_y + self.world_y,
        )
    }
}

/// The shipped layout: Kalimdor west, the Eastern Kingdoms east, Isla Zephras in the sea gap between them.
pub const LAYOUT: &[Placement] = &[
    Placement {
        map_id: 0,
        internal_name: "azeroth",
        world_x: 56,
        world_y: 18,
        footprint: Footprint {
            min_x: 23,
            max_x: 45,
            min_y: 20,
            max_y: 61,
        },
        exclusion: Exclusion::GillijimIsland,
        min_terrain_z: None,
        mccv_void_fade: None,
    },
    Placement {
        map_id: 1,
        internal_name: "kalimdor",
        world_x: 4,
        world_y: 32,
        footprint: Footprint {
            min_x: 0,
            max_x: 48,
            min_y: 0,
            max_y: 55,
        },
        exclusion: Exclusion::GmIsland,
        min_terrain_z: None,
        mccv_void_fade: None,
    },
    Placement {
        map_id: 2991,
        internal_name: "2991",
        world_x: 36,
        world_y: 17,
        footprint: Footprint {
            min_x: 25,
            max_x: 33,
            min_y: 22,
            max_y: 29,
        },
        exclusion: Exclusion::ZephrasVoidBorder,
        min_terrain_z: Some(200.0),
        mccv_void_fade: Some((0.15, 0.6)),
    },
];

/// Looks up the placement of a map id in a layout.
///
/// # Arguments
///
/// * `map_id` - The map id to find.
/// * `layout` - The layout to search, usually [`LAYOUT`].
///
/// # Returns
///
/// The matching placement.
///
/// # Errors
///
/// Returns [`EncodeError::Layout`] when the layout has no entry for the map.
pub fn placement_of(map_id: u32, layout: &[Placement]) -> Result<Placement, EncodeError> {
    layout
        .iter()
        .find(|placement| placement.map_id == map_id)
        .copied()
        .ok_or_else(|| {
            EncodeError::Layout(format!("map {map_id} has no entry in the world layout"))
        })
}

/// Maps an ADT of a placement to its world cell.
///
/// An ADT outside the recorded footprint is an error and is never clamped, because clamping would draw it over another
/// map.
///
/// # Arguments
///
/// * `placement` - Placement of the map the ADT belongs to.
/// * `x` - ADT column in the map's own numbering.
/// * `y` - ADT row in the map's own numbering.
///
/// # Returns
///
/// The world cell as `(column, row)`.
///
/// # Errors
///
/// Returns [`EncodeError::Layout`] when the ADT lies outside the footprint.
pub fn world_cell(placement: &Placement, x: i32, y: i32) -> Result<(i32, i32), EncodeError> {
    if !placement.footprint.contains(x, y) {
        return Err(EncodeError::Layout(format!(
            "ADT {x},{y} of map {} is outside its recorded footprint {:?}",
            placement.map_id, placement.footprint
        )));
    }
    Ok((x + placement.world_x, y + placement.world_y))
}

/// Checks that every placement fits the grid and no two placements overlap.
///
/// Overlap is checked on the rectangles that hold each footprint. This is conservative: two maps whose rectangles are
/// disjoint can never draw on the same cell.
///
/// # Arguments
///
/// * `placements` - The placements to check, usually [`LAYOUT`].
///
/// # Returns
///
/// `Ok(())` when the layout is consistent.
///
/// # Errors
///
/// Returns [`EncodeError::Layout`] for a duplicate map id, a rectangle outside the grid, or an overlap.
pub fn validate_layout(placements: &[Placement]) -> Result<(), EncodeError> {
    for (index, first) in placements.iter().enumerate() {
        if placements[..index]
            .iter()
            .any(|other| other.map_id == first.map_id)
        {
            return Err(EncodeError::Layout(format!(
                "map {} is placed twice",
                first.map_id
            )));
        }
        let (min_x, max_x, min_y, max_y) = first.world_rect();
        if min_x < 0 || min_y < 0 || max_x >= WORLD_SIZE_ADT || max_y >= WORLD_SIZE_ADT {
            return Err(EncodeError::Layout(format!(
                "map {} does not fit the world grid",
                first.map_id
            )));
        }
        for second in &placements[index + 1..] {
            let (s_min_x, s_max_x, s_min_y, s_max_y) = second.world_rect();
            if min_x <= s_max_x && s_min_x <= max_x && min_y <= s_max_y && s_min_y <= max_y {
                return Err(EncodeError::Layout(format!(
                    "maps {} and {} overlap on the world grid",
                    first.map_id, second.map_id
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: Footprint = Footprint {
        min_x: 0,
        max_x: 9,
        min_y: 0,
        max_y: 9,
    };

    fn test_placement(map_id: u32, world_x: i32, world_y: i32, footprint: Footprint) -> Placement {
        Placement {
            map_id,
            internal_name: "test",
            world_x,
            world_y,
            footprint,
            exclusion: Exclusion::None,
            min_terrain_z: None,
            mccv_void_fade: None,
        }
    }

    #[test]
    fn shipped_layout_is_valid_and_has_expected_baselines() {
        validate_layout(LAYOUT).expect("shipped layout must validate");
        assert_eq!(WORLD_SIZE_ADT, 128);
        let ids: Vec<u32> = LAYOUT.iter().map(|entry| entry.map_id).collect();
        assert_eq!(ids, vec![0, 1, 2991]);
        assert_eq!(
            placement_of(0, LAYOUT).expect("azeroth").min_terrain_z,
            None
        );
        assert_eq!(
            placement_of(1, LAYOUT).expect("kalimdor").min_terrain_z,
            None
        );
        assert_eq!(
            placement_of(2991, LAYOUT).expect("zephras").min_terrain_z,
            Some(200.0)
        );
        assert!(matches!(
            placement_of(9999, LAYOUT),
            Err(EncodeError::Layout(_))
        ));
    }

    #[test]
    fn shipped_continents_leave_sea_gap_without_overlap() {
        let kalimdor = placement_of(1, LAYOUT).expect("kalimdor").world_rect();
        let azeroth = placement_of(0, LAYOUT).expect("azeroth").world_rect();
        assert_eq!(kalimdor, (4, 52, 32, 87));
        assert_eq!(azeroth, (79, 101, 38, 79));
        assert_eq!(azeroth.0 - kalimdor.1 - 1, 26);
    }

    #[test]
    fn world_cell_maps_inside_and_rejects_outside_without_clamping() {
        let azeroth = placement_of(0, LAYOUT).expect("azeroth");
        assert_eq!(world_cell(&azeroth, 23, 20).expect("min corner"), (79, 38));
        assert_eq!(world_cell(&azeroth, 45, 61).expect("max corner"), (101, 79));
        assert!(matches!(
            world_cell(&azeroth, 22, 20),
            Err(EncodeError::Layout(_))
        ));
        assert!(matches!(
            world_cell(&azeroth, 46, 61),
            Err(EncodeError::Layout(_))
        ));
    }

    #[test]
    fn validate_layout_rejects_duplicates_out_of_grid_and_overlaps() {
        let overlapping = [
            test_placement(0, 10, 10, SQUARE),
            test_placement(1, 19, 15, SQUARE),
        ];
        assert!(validate_layout(&overlapping).is_err());

        let touching = [
            test_placement(0, 10, 10, SQUARE),
            test_placement(1, 20, 10, SQUARE),
        ];
        validate_layout(&touching).expect("touching edges do not overlap");

        assert!(validate_layout(&[test_placement(0, 120, 0, SQUARE)]).is_err());
        assert!(validate_layout(&[test_placement(0, -1, 0, SQUARE)]).is_err());

        let duplicate = [
            test_placement(0, 0, 0, SQUARE),
            test_placement(0, 50, 50, SQUARE),
        ];
        assert!(validate_layout(&duplicate).is_err());
    }

    #[test]
    fn exclusions_match_documented_boundary_cells() {
        assert!(!Exclusion::None.excludes(26, 56));
        assert!(Exclusion::GillijimIsland.excludes(25, 56));
        assert!(Exclusion::GillijimIsland.excludes(27, 57));
        assert!(!Exclusion::GillijimIsland.excludes(28, 56));
        assert!(Exclusion::GmIsland.excludes(0, 0));
        assert!(Exclusion::GmIsland.excludes(2, 2));
        assert!(!Exclusion::GmIsland.excludes(3, 0));
        assert!(Exclusion::ZephrasVoidBorder.excludes(25, 22));
        assert!(Exclusion::ZephrasVoidBorder.excludes(33, 29));
        assert!(!Exclusion::ZephrasVoidBorder.excludes(27, 23));
        assert!(!Exclusion::ZephrasVoidBorder.excludes(31, 28));
    }
}
