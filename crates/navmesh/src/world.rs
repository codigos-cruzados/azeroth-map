//! The router-side residency surface: a [`NavWorld`] holds one map's navmesh for one index generation in keyed slots
//! and loads and unloads whole ADTs.
//!
//! A world is built from a [`WorldSpec`], which lists the baked ADTs of the generation with the SHA-256 of each `WNAV`
//! file. [`NavWorld::prepare`] parses and validates the bytes of one ADT on any thread and [`NavWorld::commit`] makes
//! the prepared ADT resident. Unloading keeps the slot of every tile reserved, so the polygon references of a tile
//! are the same after a reload of the same bytes.
//!
//! The library navmesh is only changed through `&mut self`, so no query can outlive a tile change.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use navmesh_rs::detour::{
    EXT_LINK, Link, MeshTile, NavMesh, NavMeshParams, NavMeshQuery, POLYTYPE_GROUND, Poly, PolyRef,
    PreparedTile, QueryFilter, SlotPolicy, TileKey, TileRef, prepare_tile,
};
use navmesh_rs::{Error as LibraryError, Limits};

use crate::area::SurfaceArea;
use crate::budget::WNAV_MAX_BYTES;
use crate::error::NavError;
use crate::frame::{AdtKey, BakeBox, HALF_MAP_YD, SubtileKey, TILE_YD};
use crate::hash::sha256;
use crate::islands::IslandTable;
use crate::settings::NavSettings;
use crate::wnav::{WnavHeader, parse_wnav};

/// Node pool of a short query (a snap or an escape test).
pub const QUERY_NODES_SMALL: usize = 4_096;
/// Node pool of a long query (a corridor search).
pub const QUERY_NODES_LARGE: usize = 65_535;

/// Most polygons or vertices one tile may hold, the cap of the bake.
const TILE_CAP: usize = 65_535;

/// Source of the process-wide world ids that tell a prepared ADT which world made it.
static NEXT_WORLD_ID: AtomicU64 = AtomicU64::new(1);

/// A nav generation: the 16 hexadecimal characters of the index, held as a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Generation(pub u64);

impl Generation {
    /// Parses a generation from exactly 16 lowercase hexadecimal characters.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` unless `s` is exactly 16 characters of `0-9` and `a-f`.
    pub fn parse_hex(s: &str) -> Result<Self, NavError> {
        const RULE: &str = "generation must be 16 lowercase hex characters";
        if s.len() != 16 {
            return Err(NavError::InvalidArgument(RULE));
        }
        let mut value: u64 = 0;
        for byte in s.bytes() {
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => return Err(NavError::InvalidArgument(RULE)),
            };
            value = (value << 4) | u64::from(digit);
        }
        Ok(Self(value))
    }

    /// The 16 lowercase hexadecimal characters of the generation.
    #[must_use]
    pub fn to_hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// One baked ADT of an index: its file hash and its non-empty sub-tiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BakedAdtSpec {
    /// The ADT.
    pub adt: AdtKey,
    /// SHA-256 of the `WNAV` file of the ADT.
    pub sha256: [u8; 32],
    /// The non-empty sub-tiles of the ADT as `(sc, sr)`.
    pub subtiles: Vec<(u8, u8)>,
}

/// Everything a world needs from one index generation.
#[derive(Clone, Debug)]
pub struct WorldSpec {
    /// Map id.
    pub map_id: u32,
    /// The bake settings of the generation.
    pub settings: NavSettings,
    /// The generation.
    pub generation: Generation,
    /// Lowest height of the map's bake column in yards.
    pub z_min: f32,
    /// Highest height of the map's bake column in yards.
    pub z_max: f32,
    /// The baked ADTs.
    pub baked: Vec<BakedAdtSpec>,
    /// The islands of every baked ADT.
    pub islands: IslandTable,
}

/// One tile of a resident ADT.
#[derive(Debug)]
struct ResidentTile {
    /// The sub-tile.
    key: SubtileKey,
    /// The reference of the committed tile.
    tile_ref: TileRef,
    /// One bit per polygon, LSB first, when the settings bake indoor bits.
    indoor: Option<Vec<u8>>,
}

/// The tiles of a resident ADT and the bytes they hold.
#[derive(Debug)]
struct Resident {
    /// The committed tiles in `WNAV` record order.
    tiles: Vec<ResidentTile>,
    /// Resident bytes of the ADT, as `PreparedAdt::resident_bytes` measured them.
    bytes: usize,
}

/// What a world holds for one baked ADT.
#[derive(Debug)]
struct WorldAdt {
    /// The SHA-256 the only acceptable file has.
    sha256: [u8; 32],
    /// The resident tiles, `None` while the ADT is not resident.
    resident: Option<Resident>,
}

/// One map's navmesh for one index generation, with a keyed slot for every tile.
///
/// A tile key always takes the same slot, so polygon references do not depend on the order tiles are loaded in.
/// Loading and unloading take `&mut self`: no query can run while a tile changes.
#[derive(Debug)]
pub struct NavWorld {
    /// Id that tells a prepared ADT which world made it.
    world_id: u64,
    /// Map id.
    map_id: u32,
    /// The generation.
    generation: Generation,
    /// The bake settings of the generation.
    settings: NavSettings,
    /// The library grid parameters, kept to prepare tiles.
    params: NavMeshParams,
    /// The library limits, kept to prepare tiles.
    limits: Limits,
    /// The library navmesh.
    navmesh: NavMesh,
    /// The islands of the generation.
    islands: IslandTable,
    /// Lowest and highest height of the map's bake column in yards.
    height_range: (f32, f32),
    /// The baked ADTs, sorted.
    adts: BTreeMap<AdtKey, WorldAdt>,
}

/// One validated sub-tile of a [`PreparedAdt`].
#[derive(Debug)]
struct PreparedSubtile {
    /// The sub-tile.
    key: SubtileKey,
    /// The tile as the library parsed and validated it.
    tile: PreparedTile,
    /// The indoor bits of the sub-tile, when the file has the section.
    indoor: Option<Vec<u8>>,
}

/// A parsed and validated ADT, ready to be committed to the world that prepared it.
#[derive(Debug)]
pub struct PreparedAdt {
    /// Id of the world that prepared it.
    world_id: u64,
    /// The ADT.
    adt: AdtKey,
    /// Bytes of the file.
    file_bytes: usize,
    /// Resident bytes of the tiles and the indoor bits.
    resident_bytes: usize,
    /// The tiles in `WNAV` record order.
    subtiles: Vec<PreparedSubtile>,
}

impl PreparedAdt {
    /// The ADT the prepared file holds.
    #[must_use]
    pub fn adt(&self) -> AdtKey {
        self.adt
    }

    /// Bytes of the file that was read.
    #[must_use]
    pub fn file_bytes(&self) -> usize {
        self.file_bytes
    }

    /// Bytes the ADT holds once resident: the library's measure of every tile plus the indoor bits.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        self.resident_bytes
    }
}

/// `value` as `f32`, for grid parameters that are exact in `f32` to the precision the library uses.
#[allow(clippy::cast_possible_truncation, reason = "the library grid is f32")]
fn narrow(value: f64) -> f32 {
    value as f32
}

/// A `NavError::Library` for the step `op`.
pub(crate) fn library_error(op: &'static str, error: &LibraryError) -> NavError {
    NavError::Library {
        op,
        detail: error.to_string(),
    }
}

/// The library grid of a world: origin at the north-west corner of the map, one tile per sub-tile.
fn grid_params(settings: &NavSettings, z_min: f32) -> NavMeshParams {
    let per_edge = i32::from(settings.subtiles_per_adt);
    let tiles = 64 * per_edge;
    let origin = narrow(-HALF_MAP_YD);
    let tile_width = narrow(TILE_YD / f64::from(settings.subtiles_per_adt));
    NavMeshParams {
        orig: [origin, z_min, origin],
        tile_width,
        tile_height: tile_width,
        max_tiles: tiles * tiles,
        max_polys: i32::try_from(TILE_CAP).unwrap_or(i32::MAX),
    }
}

/// The limits the tile reader applies: the caps of the bake and of the `WNAV` file.
fn tile_limits() -> Limits {
    Limits {
        max_tile_bytes: usize::try_from(WNAV_MAX_BYTES).unwrap_or(usize::MAX),
        max_tile_polys: TILE_CAP,
        max_tile_verts: TILE_CAP,
        ..Limits::UNLIMITED
    }
}

/// Checks one baked ADT of a spec against `k` and the islands of the world.
///
/// # Errors
/// `NavError::InvalidArgument` for a sub-tile outside the `k` by `k` grid or listed twice; `NavError::BadLayout`
/// naming `islands` when the islands have no record of the ADT or one with another SHA-256.
fn check_baked(spec: &BakedAdtSpec, k: u8, islands: &IslandTable) -> Result<(), NavError> {
    let mut listed: Vec<(u8, u8)> = Vec::with_capacity(spec.subtiles.len());
    for &(sc, sr) in &spec.subtiles {
        if sc >= k || sr >= k {
            return Err(NavError::InvalidArgument("sub-tile index not below k"));
        }
        if listed.contains(&(sc, sr)) {
            return Err(NavError::InvalidArgument("duplicate sub-tile"));
        }
        listed.push((sc, sr));
    }
    if islands.sha256_of(spec.adt) != Some(spec.sha256) {
        return Err(NavError::BadLayout("islands"));
    }
    Ok(())
}

impl NavWorld {
    /// Builds an empty world: keyed slots over the whole map grid, every non-empty sub-tile of every baked ADT marked
    /// as known, and the islands table kept.
    ///
    /// # Errors
    /// `NavError::InvalidSettings` for settings that break a rule; `NavError::InvalidArgument` for a duplicate ADT, a
    /// sub-tile outside `k` or listed twice, or a height range that is not finite and ordered; `NavError::BadLayout`
    /// naming `islands` when an ADT has no islands record with the same SHA-256; `NavError::Library` when the library
    /// refuses the grid.
    pub fn new(spec: WorldSpec) -> Result<Self, NavError> {
        spec.settings.validate()?;
        let is_range_valid =
            spec.z_min.is_finite() && spec.z_max.is_finite() && spec.z_min <= spec.z_max;
        if !is_range_valid {
            return Err(NavError::InvalidArgument(
                "height range must be finite and ordered",
            ));
        }
        let k = spec.settings.subtiles_per_adt;
        let mut adts: BTreeMap<AdtKey, WorldAdt> = BTreeMap::new();
        for baked in &spec.baked {
            check_baked(baked, k, &spec.islands)?;
            let entry = WorldAdt {
                sha256: baked.sha256,
                resident: None,
            };
            if adts.insert(baked.adt, entry).is_some() {
                return Err(NavError::InvalidArgument("duplicate ADT"));
            }
        }

        let params = grid_params(&spec.settings, spec.z_min);
        let limits = tile_limits();
        let tiles = 64 * u32::from(k);
        let policy = SlotPolicy::Keyed {
            origin: [0, 0],
            width: tiles,
            height: tiles,
            max_layers: 1,
        };
        let mut navmesh = NavMesh::with_policy(&params, limits, policy)
            .map_err(|error| library_error("with_policy", &error))?;
        for baked in &spec.baked {
            for &(sc, sr) in &baked.subtiles {
                let sub = SubtileKey {
                    adt: baked.adt,
                    sc,
                    sr,
                };
                let (x, y) = sub.detour_tile(k)?;
                navmesh.mark_known(TileKey { x, y }, 1);
            }
        }
        Ok(Self {
            world_id: NEXT_WORLD_ID.fetch_add(1, Ordering::Relaxed),
            map_id: spec.map_id,
            generation: spec.generation,
            settings: spec.settings,
            params,
            limits,
            navmesh,
            islands: spec.islands,
            height_range: (spec.z_min, spec.z_max),
            adts,
        })
    }

    /// The map id.
    #[must_use]
    pub fn map_id(&self) -> u32 {
        self.map_id
    }

    /// The generation of the index the world was built from.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// The bake settings of the generation.
    #[must_use]
    pub fn settings(&self) -> &NavSettings {
        &self.settings
    }

    /// Parses and validates the `WNAV` file of `adt` without changing the world, so it can run on any thread.
    ///
    /// The SHA-256 of `bytes` must equal the one the generation records for the ADT, so bytes of another generation
    /// never enter this world and a slot kept for an unloaded tile never meets different bytes. The check runs on
    /// every call. The header must name this map, this ADT, this world's sub-tile count and settings hash, and every
    /// tile goes through the library's validating reader and must sit at the Detour tile coordinates of its record.
    ///
    /// # Arguments
    /// `adt` is the ADT the bytes should hold and `bytes` the whole file.
    ///
    /// # Errors
    /// `NavError::NotKnown` for an ADT that is not baked in this generation; `NavError::HashMismatch` for other
    /// bytes than the generation records; `NavError::BadMagic`, `NavError::UnsupportedVersion`,
    /// `NavError::Truncated` and `NavError::BadLayout` for a file that breaks the structure of the format;
    /// `NavError::SettingsMismatch` for another sub-tile count or settings hash than the world's;
    /// `NavError::WrongMap` and `NavError::WrongAdt` for a header that names another map or ADT;
    /// `NavError::Library` for a tile the library rejects.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "the caller hands over the buffer it read; the file is dropped when the tiles are copied out"
    )]
    pub fn prepare(&self, adt: AdtKey, bytes: Vec<u8>) -> Result<PreparedAdt, NavError> {
        let entry = self.adts.get(&adt).ok_or(NavError::NotKnown(adt))?;
        if sha256(&bytes) != entry.sha256 {
            return Err(NavError::HashMismatch { adt });
        }
        let parsed = parse_wnav(&bytes)?;
        self.check_context(adt, &parsed.header)?;

        let k = self.settings.subtiles_per_adt;
        let mut subtiles = Vec::with_capacity(parsed.records.len());
        let mut resident_bytes: usize = 0;
        for record in &parsed.records {
            let key = SubtileKey {
                adt,
                sc: record.sc,
                sr: record.sr,
            };
            let (x, y) = key.detour_tile(k)?;
            let tile = prepare_tile(&self.params, self.limits, record.dnav.to_vec())
                .map_err(|error| library_error("prepare_tile", &error))?;
            if tile.key() != (TileKey { x, y }) {
                return Err(NavError::BadLayout("dnav tile coordinates"));
            }
            let indoor = record.indoor.map(<[u8]>::to_vec);
            resident_bytes += tile.resident_bytes() + indoor.as_ref().map_or(0, Vec::len);
            subtiles.push(PreparedSubtile { key, tile, indoor });
        }
        Ok(PreparedAdt {
            world_id: self.world_id,
            adt,
            file_bytes: bytes.len(),
            resident_bytes,
            subtiles,
        })
    }

    /// Checks the header of a file against the world.
    ///
    /// # Errors
    /// `NavError::WrongMap`, `NavError::WrongAdt` and `NavError::SettingsMismatch`, see [`NavWorld::prepare`].
    fn check_context(&self, adt: AdtKey, header: &WnavHeader) -> Result<(), NavError> {
        if header.map_id != self.map_id {
            return Err(NavError::WrongMap);
        }
        if header.adt != adt {
            return Err(NavError::WrongAdt);
        }
        let has_same_k = header.k == self.settings.subtiles_per_adt;
        let has_same_hash = header.settings_hash == self.settings.settings_hash();
        if !(has_same_k && has_same_hash) {
            return Err(NavError::SettingsMismatch);
        }
        Ok(())
    }

    /// Makes every tile of a prepared ADT resident, all or nothing: when the library refuses a tile, the tiles
    /// already committed are unloaded again.
    ///
    /// # Errors
    /// `NavError::ForeignPrepared` for an ADT prepared by another world; `NavError::AlreadyResident` when the ADT is
    /// resident; `NavError::NotKnown` when the ADT is not baked in this generation; `NavError::Library` when the
    /// library refuses a tile.
    pub fn commit(&mut self, adt: PreparedAdt) -> Result<(), NavError> {
        if adt.world_id != self.world_id {
            return Err(NavError::ForeignPrepared);
        }
        let entry = self
            .adts
            .get_mut(&adt.adt)
            .ok_or(NavError::NotKnown(adt.adt))?;
        if entry.resident.is_some() {
            return Err(NavError::AlreadyResident(adt.adt));
        }
        let mut tiles: Vec<ResidentTile> = Vec::with_capacity(adt.subtiles.len());
        for subtile in adt.subtiles {
            match self.navmesh.commit(subtile.tile) {
                Ok(tile_ref) => tiles.push(ResidentTile {
                    key: subtile.key,
                    tile_ref,
                    indoor: subtile.indoor,
                }),
                Err(error) => {
                    for committed in tiles.iter().rev() {
                        let unloaded = self.navmesh.unload_tile(committed.tile_ref);
                        debug_assert!(unloaded.is_ok(), "the rollback of a commit failed");
                    }
                    return Err(library_error("commit", &error));
                }
            }
        }
        entry.resident = Some(Resident {
            tiles,
            bytes: adt.resident_bytes,
        });
        Ok(())
    }

    /// Unloads every tile of a resident ADT and returns the resident bytes freed. The slot of every tile stays
    /// reserved, so a later commit of the same bytes gives the same polygon references.
    ///
    /// # Errors
    /// `NavError::NotResident` when the ADT is not resident; `NavError::Library` when the library refuses an unload,
    /// in which case the tiles not yet unloaded stay resident.
    pub fn unload(&mut self, adt: AdtKey) -> Result<usize, NavError> {
        let entry = self.adts.get_mut(&adt).ok_or(NavError::NotResident(adt))?;
        let mut resident = entry.resident.take().ok_or(NavError::NotResident(adt))?;
        while let Some(tile) = resident.tiles.pop() {
            if let Err(error) = self.navmesh.unload_tile(tile.tile_ref) {
                resident.tiles.push(tile);
                entry.resident = Some(resident);
                return Err(library_error("unload_tile", &error));
            }
        }
        Ok(resident.bytes)
    }

    /// The SHA-256 the world accepts for `adt`, `None` when the ADT is not baked in this generation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn baked_sha256(&self, adt: AdtKey) -> Option<[u8; 32]> {
        self.adts.get(&adt).map(|entry| entry.sha256)
    }

    /// Whether `adt` is resident.
    #[must_use]
    pub fn is_resident(&self, adt: AdtKey) -> bool {
        self.adts
            .get(&adt)
            .is_some_and(|entry| entry.resident.is_some())
    }

    /// The baked ADTs of this generation, sorted.
    #[must_use]
    pub fn known_adts(&self) -> Vec<AdtKey> {
        self.adts.keys().copied().collect()
    }

    /// The resident ADTs, sorted.
    #[must_use]
    pub fn resident_adts(&self) -> Vec<AdtKey> {
        self.adts
            .iter()
            .filter(|(_, entry)| entry.resident.is_some())
            .map(|(adt, _)| *adt)
            .collect()
    }

    /// The known ADTs whose box meets the horizontal box `b`, sorted: the load list for snaps and corridors. Boxes
    /// that only touch along an edge or a corner meet. A box whose minimum is above its maximum, or that holds a
    /// value that is not a number, meets nothing.
    #[must_use]
    pub fn adts_in_box(&self, b: &BakeBox) -> Vec<AdtKey> {
        let is_ordered = b.min_x <= b.max_x && b.min_y <= b.max_y;
        if !is_ordered {
            return Vec::new();
        }
        self.adts
            .keys()
            .copied()
            .filter(|adt| {
                let area = adt.bounds();
                area.min_x <= b.max_x
                    && area.max_x >= b.min_x
                    && area.min_y <= b.max_y
                    && area.max_y >= b.min_y
            })
            .collect()
    }

    /// Sum of [`PreparedAdt::resident_bytes`] of the resident ADTs: the measure the residency policy of the router
    /// works with.
    ///
    /// Router memory is bounded by `M_router <= R + W x Q + I + S + 2 x R_swap`. `R` is this value, estimated as
    /// [`crate::RESIDENT_BYTES_PER_FILE_BYTE`] times the file bytes until the factor is measured; `W x Q` is the
    /// worker count times the query memory, `I` the islands tables plus the parsed indexes, `S` the router's own
    /// state and `R_swap` the resident bytes of a generation being swapped in. The budget is the router's.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        self.adts
            .values()
            .filter_map(|entry| entry.resident.as_ref())
            .map(|resident| resident.bytes)
            .sum()
    }

    /// Bytes of the islands table this world holds: the `I` of the router memory bound described at
    /// [`NavWorld::resident_bytes`].
    #[must_use]
    pub fn island_bytes(&self) -> usize {
        self.islands.heap_bytes()
    }

    /// The library navmesh, for the queries.
    pub(crate) fn navmesh(&self) -> &NavMesh {
        &self.navmesh
    }

    /// The islands table of the generation, for the queries.
    pub(crate) fn islands(&self) -> &IslandTable {
        &self.islands
    }

    /// The id of the world, the tag of every handle it hands out.
    pub(crate) fn world_id(&self) -> u64 {
        self.world_id
    }

    /// Lowest and highest height of the map's bake column in yards, as the spec gave them.
    pub(crate) fn height_range(&self) -> (f32, f32) {
        self.height_range
    }

    /// The indoor bits of the resident tile of `sub`, one per polygon, LSB first; `None` when the tile is not
    /// resident or the settings bake no indoor bits.
    pub(crate) fn indoor_bits(&self, sub: SubtileKey) -> Option<&[u8]> {
        self.resident_tile(sub)?.indoor.as_deref()
    }

    /// The resident tile of `sub`.
    fn resident_tile(&self, sub: SubtileKey) -> Option<&ResidentTile> {
        let entry = self.adts.get(&sub.adt)?;
        let resident = entry.resident.as_ref()?;
        resident.tiles.iter().find(|tile| tile.key == sub)
    }
}

/// A polygon of a world: its sub-tile and its index inside the tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PolyKey {
    /// The sub-tile of the polygon.
    pub(crate) sub: SubtileKey,
    /// Index of the polygon inside the tile.
    pub(crate) index: u32,
}

/// The surface of one polygon over a point, as the probe reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SurfaceHit {
    /// The polygon.
    pub(crate) poly: PolyKey,
    /// Area of the polygon.
    pub(crate) area: SurfaceArea,
    /// Whether the polygon is indoor.
    pub(crate) indoor: bool,
    /// Height of the detail surface over the point, bias-corrected.
    pub(crate) z: f32,
}

/// One boundary edge of a ground polygon that faces a neighbouring tile.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BorderEdge {
    /// Index of the polygon inside the tile.
    pub(crate) poly: u32,
    /// Index of the edge inside the polygon.
    pub(crate) edge: u8,
    /// Coordinate perpendicular to the border in library frame (`x` for sides 0/4, `z` for sides 2/6).
    pub(crate) coord: f32,
    /// Position along the border and height of the end with the lower position, library frame.
    pub(crate) low: [f32; 2],
    /// Position along the border and height of the end with the higher position, library frame.
    pub(crate) high: [f32; 2],
    /// `(tile slot, polygon index)` of every polygon the edge has an external link to.
    pub(crate) linked_to: Vec<(u32, u32)>,
}

/// The border edges of one resident tile that face one side.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BorderTile {
    /// Slot of the tile in the library navmesh.
    pub(crate) slot: u32,
    /// Climb the tile was baked for, in yards.
    pub(crate) climb: f32,
    /// The edges, in polygon then edge order.
    pub(crate) edges: Vec<BorderEdge>,
}

/// Half extent of the horizontal box of a surface query, in yards.
const SURFACE_PROBE_HALF_YD: f32 = 0.01;
/// Extra height on both sides of the band of a surface query, in yards, so a polygon whose detail surface leaves
/// the range of its vertices is still found.
const SURFACE_PROBE_MARGIN_YD: f32 = 1.0;

/// A filter that lets every polygon pass.
struct PassAll;

impl QueryFilter for PassAll {
    fn pass_filter(&self, _r: PolyRef, _tile: &MeshTile, _poly: &Poly) -> bool {
        true
    }

    fn cost(
        &self,
        _pa: &[f32; 3],
        _pb: &[f32; 3],
        _prev: Option<(PolyRef, &MeshTile, &Poly)>,
        _cur: (PolyRef, &MeshTile, &Poly),
        _next: Option<(PolyRef, &MeshTile, &Poly)>,
    ) -> f32 {
        1.0
    }
}

/// The links of `poly` in the link pool of `tile`, bounded by the pool size.
fn links_of<'a>(tile: &'a MeshTile, poly: &Poly) -> impl Iterator<Item = &'a Link> {
    let first = tile.links.get(poly.first_link as usize);
    std::iter::successors(first, |link| tile.links.get(link.next as usize)).take(tile.links.len())
}

/// `index` as `u32`, for polygon indices that are far below the range.
fn index_u32(index: usize) -> Result<u32, NavError> {
    u32::try_from(index).map_err(|_| NavError::BadLayout("polygon index"))
}

impl NavWorld {
    /// The resident tile of `sub` as the library holds it.
    ///
    /// # Errors
    /// `NavError::NotResident` when the sub-tile is not resident.
    fn library_tile(&self, sub: SubtileKey) -> Result<(&ResidentTile, &MeshTile), NavError> {
        let resident = self
            .resident_tile(sub)
            .ok_or(NavError::NotResident(sub.adt))?;
        let tile = self
            .navmesh
            .tile_by_ref(resident.tile_ref)
            .ok_or(NavError::NotResident(sub.adt))?;
        Ok((resident, tile))
    }

    /// The sub-tile a library tile holds.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` when the tile coordinates are outside the grid.
    fn subtile_of_tile(&self, tile: &MeshTile) -> Result<SubtileKey, NavError> {
        let k = self.settings.subtiles_per_adt;
        SubtileKey::from_detour_tile(tile.header.x, tile.header.y, k)
    }

    /// Every link of the link pool of every polygon of the resident ADT `adt`, as `(from, to)`: ground and off-mesh
    /// polygons, in-tile, cross-tile and off-mesh links, in the order of the tiles, polygons and links.
    ///
    /// # Errors
    /// `NavError::NotKnown` for an ADT that is not baked in the generation; `NavError::NotResident` when it is not
    /// resident; `NavError::Library` when a link names a polygon that is not resident;
    /// `NavError::InvalidArgument` for a tile outside the grid.
    pub(crate) fn polygon_links(&self, adt: AdtKey) -> Result<Vec<(PolyKey, PolyKey)>, NavError> {
        let entry = self.adts.get(&adt).ok_or(NavError::NotKnown(adt))?;
        let resident = entry.resident.as_ref().ok_or(NavError::NotResident(adt))?;
        let mut pairs = Vec::new();
        for resident_tile in &resident.tiles {
            let (_, tile) = self.library_tile(resident_tile.key)?;
            for (index, poly) in tile.polys.iter().enumerate() {
                let from = PolyKey {
                    sub: resident_tile.key,
                    index: index_u32(index)?,
                };
                for link in links_of(tile, poly) {
                    let (target_tile, _) = self
                        .navmesh
                        .tile_and_poly_by_ref(link.r#ref)
                        .map_err(|error| library_error("tile_and_poly_by_ref", &error))?;
                    let to = PolyKey {
                        sub: self.subtile_of_tile(target_tile)?,
                        index: self.navmesh.decode_poly_id_poly(link.r#ref),
                    };
                    pairs.push((from, to));
                }
            }
        }
        Ok(pairs)
    }

    /// Whether the off-mesh polygon of link `link_id` has a link at its start (`edge` 0) and at its end (`edge` 1).
    ///
    /// # Errors
    /// `NavError::UnknownLink` when no resident tile holds a connection with the id.
    pub(crate) fn off_mesh_ends(&self, link_id: u32) -> Result<[bool; 2], NavError> {
        for entry in self.adts.values() {
            let Some(resident) = entry.resident.as_ref() else {
                continue;
            };
            for resident_tile in &resident.tiles {
                let Some(tile) = self.navmesh.tile_by_ref(resident_tile.tile_ref) else {
                    continue;
                };
                let found = tile
                    .off_mesh_cons
                    .iter()
                    .find(|connection| connection.user_id == link_id);
                let Some(connection) = found else {
                    continue;
                };
                let Some(poly) = tile.polys.get(usize::from(connection.poly)) else {
                    continue;
                };
                let mut ends = [false; 2];
                for link in links_of(tile, poly) {
                    if let Some(slot) = ends.get_mut(usize::from(link.edge)) {
                        *slot = true;
                    }
                }
                return Ok(ends);
            }
        }
        Err(NavError::UnknownLink(link_id))
    }

    /// The border edges of the resident tile of `sub` that face `side` (0 east in tile `x`, 2 in tile `z`, 4 and 6 the
    /// opposite directions, as Detour numbers them).
    ///
    /// # Errors
    /// `NavError::NotResident` when the sub-tile is not resident; `NavError::InvalidArgument` for another side.
    pub(crate) fn border_tile(&self, sub: SubtileKey, side: u8) -> Result<BorderTile, NavError> {
        if !matches!(side, 0 | 2 | 4 | 6) {
            return Err(NavError::InvalidArgument("side must be 0, 2, 4 or 6"));
        }
        let (resident, tile) = self.library_tile(sub)?;
        let slot = self.navmesh.decode_poly_id_tile(resident.tile_ref);
        // The border of a side 0 or 4 neighbour runs along the library z axis, that of side 2 or 6 along x.
        let axis = if side == 0 || side == 4 { 2 } else { 0 };
        let perp = if side == 0 || side == 4 { 0 } else { 2 };
        let mut edges = Vec::new();
        for (poly_index, poly) in tile.polys.iter().enumerate() {
            if poly.poly_type() != POLYTYPE_GROUND {
                continue;
            }
            let count = usize::from(poly.vert_count);
            for edge in 0..count {
                let marker = poly.neis[edge];
                let faces_side = marker & EXT_LINK != 0 && marker & 0xff == u16::from(side);
                if !faces_side {
                    continue;
                }
                let a = vertex(tile, poly.verts[edge]);
                let b = vertex(tile, poly.verts[(edge + 1) % count]);
                let (low, high) = if a[axis] <= b[axis] {
                    ([a[axis], a[1]], [b[axis], b[1]])
                } else {
                    ([b[axis], b[1]], [a[axis], a[1]])
                };
                let mut linked_to = Vec::new();
                for link in links_of(tile, poly) {
                    if usize::from(link.edge) == edge {
                        let (_, tile_slot, target) = self.navmesh.decode_poly_id(link.r#ref);
                        linked_to.push((tile_slot, target));
                    }
                }
                edges.push(BorderEdge {
                    poly: index_u32(poly_index)?,
                    edge: u8::try_from(edge).map_err(|_| NavError::BadLayout("edge index"))?,
                    coord: a[perp],
                    low,
                    high,
                    linked_to,
                });
            }
        }
        Ok(BorderTile {
            slot,
            climb: tile.header.walkable_climb,
            edges,
        })
    }

    /// Every ground polygon whose detail surface lies over `(x, y)` with a bias-corrected height in
    /// `[z_low, z_high]`, in the order the library lists them. Every area is considered.
    ///
    /// # Errors
    /// `NavError::Library` when the library refuses the query; `NavError::UnknownArea` for a polygon outside the area
    /// table; `NavError::InvalidArgument` for a tile outside the grid.
    pub(crate) fn surfaces_at(
        &self,
        x: f32,
        y: f32,
        z_low: f32,
        z_high: f32,
    ) -> Result<Vec<SurfaceHit>, NavError> {
        let bias = self.settings.surface_bias_yd();
        let query =
            NavMeshQuery::new(&self.navmesh, 1).map_err(|error| library_error("query", &error))?;
        let middle = f32::midpoint(z_low, z_high) + bias;
        let half_height = (z_high - z_low) / 2.0 + SURFACE_PROBE_MARGIN_YD;
        let centre = [y, middle, x];
        let half = [SURFACE_PROBE_HALF_YD, half_height, SURFACE_PROBE_HALF_YD];
        let mut found: Vec<PolyRef> = Vec::new();
        query
            .query_polygons_with(&centre, &half, &PassAll, &mut |tile, index, r| {
                let is_ground = tile
                    .polys
                    .get(index)
                    .is_some_and(|poly| poly.poly_type() == POLYTYPE_GROUND);
                if is_ground {
                    found.push(r);
                }
            })
            .map_err(|error| library_error("query_polygons_with", &error))?;

        let mut hits = Vec::new();
        for r in found {
            let (closest, is_over) = query
                .closest_point_on_poly(r, &[y, 0.0, x])
                .map_err(|error| library_error("closest_point_on_poly", &error))?;
            let z = closest[1] - bias;
            let is_in_band = is_over && z >= z_low && z <= z_high;
            if !is_in_band {
                continue;
            }
            let (tile, poly) = self
                .navmesh
                .tile_and_poly_by_ref(r)
                .map_err(|error| library_error("tile_and_poly_by_ref", &error))?;
            let key = PolyKey {
                sub: self.subtile_of_tile(tile)?,
                index: self.navmesh.decode_poly_id_poly(r),
            };
            hits.push(SurfaceHit {
                poly: key,
                area: SurfaceArea::from_id(poly.area())?,
                indoor: self.is_indoor(key.sub, key.index),
                z,
            });
        }
        Ok(hits)
    }

    /// Whether polygon `index` of the resident tile of `sub` is indoor; false when the world bakes no indoor bits.
    pub(crate) fn is_indoor(&self, sub: SubtileKey, index: u32) -> bool {
        let Some(bits) = self.indoor_bits(sub) else {
            return false;
        };
        let at = index as usize;
        bits.get(at / 8)
            .is_some_and(|byte| (byte >> (at % 8)) & 1 == 1)
    }

    /// Surface area of polygon `index` of the resident tile of `sub`.
    ///
    /// # Errors
    /// `NavError::NotResident` when the sub-tile is not resident; `NavError::BadLayout` when `index` is out of range;
    /// `NavError::UnknownArea` when the polygon carries an area id outside 1 to 8.
    pub(crate) fn poly_area(&self, sub: SubtileKey, index: u32) -> Result<SurfaceArea, NavError> {
        let (_, tile) = self.library_tile(sub)?;
        let poly = tile
            .polys
            .get(index as usize)
            .ok_or(NavError::BadLayout("polygon index"))?;
        SurfaceArea::from_id(poly.area())
    }
}

/// Vertex `at` of `tile` in the library frame.
fn vertex(tile: &MeshTile, at: u16) -> [f32; 3] {
    let base = usize::from(at) * 3;
    match tile.verts.get(base..base + 3) {
        Some(&[x, y, z]) => [x, y, z],
        _ => [0.0; 3],
    }
}
