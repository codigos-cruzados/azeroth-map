//! Coordinate conversions between WoW world yards and the stitched world plane (port of `importer/src/wowmap_import/coords.py`).
//!
//! The importer stores points as WGS 84 `(lng, lat)`, the exact inverse of the engine's `lngLatToWorldYards`.

use crate::world::{LAYOUT, Placement, WORLD_SIZE_ADT};
use wowread::wmo::ADT_SIZE_YARDS;

/// Largest latitude Web Mercator supports.
pub const MAX_WEB_MERCATOR_LAT: f64 = 85.051_128_779_806_6;

/// Index of the ADT that holds the WoW continent origin.
pub const ADT_ORIGIN_INDEX: f64 = 32.0;

/// Converts WoW continent yards to fractional map-local ADT coordinates.
///
/// `+X` points north and `+Y` west, with `(0, 0)` at ADT `(32, 32)`; the result grows east and south.
///
/// # Arguments
///
/// * `wow_x` - WoW north/south coordinate in yards.
/// * `wow_y` - WoW west/east coordinate in yards.
///
/// # Returns
///
/// `(adt_x, adt_y)` in map-local ADT cells.
#[must_use]
pub fn wow_to_adt_coords(wow_x: f64, wow_y: f64) -> (f64, f64) {
    (
        ADT_ORIGIN_INDEX - wow_y / ADT_SIZE_YARDS,
        ADT_ORIGIN_INDEX - wow_x / ADT_SIZE_YARDS,
    )
}

/// Converts WoW continent yards to normalised coordinates on the stitched world grid.
///
/// # Arguments
///
/// * `placement` - Placement of the continent on the world grid.
/// * `wow_x` - WoW north/south coordinate in yards.
/// * `wow_y` - WoW west/east coordinate in yards.
///
/// # Returns
///
/// `(u, v)` in `0..=1`, `u` east and `v` south.
#[must_use]
pub fn wow_to_world_uv(placement: &Placement, wow_x: f64, wow_y: f64) -> (f64, f64) {
    let (adt_x, adt_y) = wow_to_adt_coords(wow_x, wow_y);
    (
        (adt_x + f64::from(placement.world_x)) / f64::from(WORLD_SIZE_ADT),
        (adt_y + f64::from(placement.world_y)) / f64::from(WORLD_SIZE_ADT),
    )
}

/// Projects normalised world coordinates to WGS 84 degrees.
///
/// # Arguments
///
/// * `world_u` - Horizontal coordinate in `0..=1` (west to east).
/// * `world_v` - Vertical coordinate in `0..=1` (north to south).
///
/// # Returns
///
/// `(lng, lat)` in degrees.
#[must_use]
pub fn world_uv_to_lng_lat(world_u: f64, world_v: f64) -> (f64, f64) {
    let lng = world_u * 360.0 - 180.0;
    let lat = (std::f64::consts::PI * (1.0 - 2.0 * world_v))
        .sinh()
        .atan()
        .to_degrees();
    (lng, lat)
}

/// Converts WoW continent yards to engine world yards on the stitched world plane.
///
/// # Arguments
///
/// * `placement` - Placement of the continent.
/// * `wow_x` - WoW north/south coordinate in yards.
/// * `wow_y` - WoW west/east coordinate in yards.
///
/// # Returns
///
/// `(world_x, world_y)` in engine yards, origin at the north-west corner.
#[must_use]
pub fn wow_to_world_yards(placement: &Placement, wow_x: f64, wow_y: f64) -> (f64, f64) {
    let (u, v) = wow_to_world_uv(placement, wow_x, wow_y);
    let extent = f64::from(WORLD_SIZE_ADT) * ADT_SIZE_YARDS;
    (u * extent, v * extent)
}

/// Projects WGS 84 degrees into engine world yards, the exact inverse of [`world_uv_to_lng_lat`].
///
/// # Arguments
///
/// * `lng` - Longitude in degrees.
/// * `lat` - Latitude in degrees, clamped to the Web Mercator limit.
///
/// # Returns
///
/// `(world_x, world_y)` in engine yards.
#[must_use]
pub fn lng_lat_to_world_yards(lng: f64, lat: f64) -> (f64, f64) {
    let u = (lng + 180.0) / 360.0;
    let clamped = lat.clamp(-MAX_WEB_MERCATOR_LAT, MAX_WEB_MERCATOR_LAT);
    let radians = clamped.to_radians();
    let v = (1.0 - (radians.tan() + 1.0 / radians.cos()).ln() / std::f64::consts::PI) / 2.0;
    let extent = f64::from(WORLD_SIZE_ADT) * ADT_SIZE_YARDS;
    (u * extent, v * extent)
}

/// Converts a stored `map_points.geom` point on the stitched plane to client world `(x, y)` of `map_id`.
///
/// Exact inverse of [`wow_to_lng_lat`].
///
/// # Arguments
///
/// * `map_id` - Numeric WoW continent map identifier.
/// * `lng` - Longitude in degrees (`EPSG:4326`).
/// * `lat` - Latitude in degrees (`EPSG:4326`).
///
/// # Returns
///
/// `(x_yd, y_yd)` in client world yards (`+X` north, `+Y` west).
///
/// # Errors
///
/// Returns [`crate::error::EncodeError::Layout`] when `map_id` has no entry in [`LAYOUT`].
pub fn lng_lat_to_client_xy(
    map_id: u32,
    lng: f64,
    lat: f64,
) -> Result<(f64, f64), crate::error::EncodeError> {
    let placement = crate::world::placement_of(map_id, LAYOUT)?;
    let (world_x, world_y) = lng_lat_to_world_yards(lng, lat);
    let adt_x = world_x / ADT_SIZE_YARDS - f64::from(placement.world_x);
    let adt_y = world_y / ADT_SIZE_YARDS - f64::from(placement.world_y);
    let y_yd = (ADT_ORIGIN_INDEX - adt_x) * ADT_SIZE_YARDS;
    let x_yd = (ADT_ORIGIN_INDEX - adt_y) * ADT_SIZE_YARDS;
    Ok((x_yd, y_yd))
}

/// Converts WoW continent yards directly to WGS 84 degrees using the shared [`LAYOUT`].
///
/// # Arguments
///
/// * `map_id` - Continent map id.
/// * `wow_x` - WoW north/south coordinate in yards.
/// * `wow_y` - WoW west/east coordinate in yards.
///
/// # Returns
///
/// `(lng, lat)` in degrees, or `None` when the layout has no placement for the map.
#[must_use]
pub fn wow_to_lng_lat(map_id: u32, wow_x: f64, wow_y: f64) -> Option<(f64, f64)> {
    let placement = LAYOUT.iter().find(|placement| placement.map_id == map_id)?;
    let (u, v) = wow_to_world_uv(placement, wow_x, wow_y);
    Some(world_uv_to_lng_lat(u, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_world_centre_is_the_map_centre() {
        assert_eq!(world_uv_to_lng_lat(0.5, 0.5), (0.0, -0.0));
    }

    #[test]
    fn adt_coordinates_grow_east_and_south() {
        let (adt_x, adt_y) = wow_to_adt_coords(0.0, 0.0);
        assert_eq!((adt_x, adt_y), (32.0, 32.0));
    }

    #[test]
    fn wow_to_lng_lat_and_lng_lat_to_client_xy_round_trip() {
        let cases = [
            (0_u32, -8949.95, -132.493),
            (0_u32, 1629.0, 240.5),
            (1_u32, 1500.25, -4400.75),
            (2991_u32, 2100.0, 1450.0),
        ];
        for (map_id, wow_x, wow_y) in cases {
            let (lng, lat) = wow_to_lng_lat(map_id, wow_x, wow_y).expect("placed map");
            let (round_x, round_y) = lng_lat_to_client_xy(map_id, lng, lat).expect("inverse");
            assert!(
                (round_x - wow_x).abs() < 0.001,
                "map {map_id}: x {round_x} vs {wow_x}"
            );
            assert!(
                (round_y - wow_y).abs() < 0.001,
                "map {map_id}: y {round_y} vs {wow_y}"
            );
        }
        assert!(lng_lat_to_client_xy(999_999, 0.0, 0.0).is_err());
    }

    #[test]
    fn client_frame_fixture_matches_wow_to_world_yards() {
        use crate::world::{Exclusion, Footprint};
        use serde_json::Value;

        let raw =
            include_str!("../../../packages/engine/src/tiles/__fixtures__/client-frame-v1.json");
        let fixture: Value = serde_json::from_str(raw).expect("valid client-frame fixture");
        assert_eq!(fixture["version"].as_u64(), Some(1));

        let frames = fixture["frames"].as_array().expect("frames array");
        let layout: Vec<Placement> = frames
            .iter()
            .map(|frame| {
                let fp = &frame["footprint"];
                let baseline = frame["displayBaselineZ"].as_f64().unwrap_or(0.0);
                Placement {
                    map_id: u32::try_from(frame["mapId"].as_u64().expect("mapId")).expect("u32"),
                    internal_name: "fixture",
                    world_x: i32::try_from(frame["worldX"].as_i64().expect("worldX")).expect("i32"),
                    world_y: i32::try_from(frame["worldY"].as_i64().expect("worldY")).expect("i32"),
                    footprint: Footprint {
                        min_x: i32::try_from(fp["minX"].as_i64().expect("minX")).expect("i32"),
                        max_x: i32::try_from(fp["maxX"].as_i64().expect("maxX")).expect("i32"),
                        min_y: i32::try_from(fp["minY"].as_i64().expect("minY")).expect("i32"),
                        max_y: i32::try_from(fp["maxY"].as_i64().expect("maxY")).expect("i32"),
                    },
                    exclusion: Exclusion::None,
                    min_terrain_z: Some(baseline),
                    mccv_void_fade: None,
                }
            })
            .collect();

        let vectors = fixture["toEngine"].as_array().expect("toEngine array");
        assert!(!vectors.is_empty());
        for vector in vectors {
            let map_id = u32::try_from(vector["mapId"].as_u64().expect("mapId")).expect("u32");
            let placement = layout
                .iter()
                .find(|entry| entry.map_id == map_id)
                .expect("fixture placement");
            let x = vector["x"].as_f64().expect("x");
            let y = vector["y"].as_f64().expect("y");
            let expected_x = vector["engineX"].as_f64().expect("engineX");
            let expected_y = vector["engineY"].as_f64().expect("engineY");
            let (actual_x, actual_y) = wow_to_world_yards(placement, x, y);
            assert!(
                (actual_x - expected_x).abs() < 1e-6,
                "map {map_id} x: {actual_x} vs {expected_x}"
            );
            assert!(
                (actual_y - expected_y).abs() < 1e-6,
                "map {map_id} y: {actual_y} vs {expected_y}"
            );
        }
    }

    #[test]
    fn world_uv_lng_lat_and_world_yards_round_trip() {
        let samples = [(0.05, 0.2), (0.5, 0.5), (0.95, 0.8), (0.25, 0.75)];
        let extent = f64::from(WORLD_SIZE_ADT) * ADT_SIZE_YARDS;
        for (u, v) in samples {
            let (lng, lat) = world_uv_to_lng_lat(u, v);
            let (wx, wy) = lng_lat_to_world_yards(lng, lat);
            assert!((wx - u * extent).abs() < 1e-6);
            assert!((wy - v * extent).abs() < 1e-6);
        }
    }
}
