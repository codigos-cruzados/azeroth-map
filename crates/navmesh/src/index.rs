//! The index files of a bake: the nav `index.json` of one map and the walk `index.json` that follows it.
//!
//! Both are plain JSON read and written through `serde_json::Value`, with every object written in ascending key order
//! and no insignificant white space, so equal content gives equal bytes. Reading reports every problem at once, each
//! as a JSON pointer and a fixed text, instead of stopping at the first.
//!
//! # Swap rule
//! Files named by an index are content-addressed and never rewritten. The index is written last, after every file it
//! names. `index.prev.json` keeps the previous generation's files named for one more run and is never read by the
//! router. A router builds a new world from [`NavIndex::world_spec`] when the `generation` of the index changed and
//! swaps it for the old one whole.

use serde_json::{Map, Number, Value};

use crate::area::{AREAS, DefaultCost};
use crate::error::NavError;
use crate::frame::{AdtKey, WorldPoint};
use crate::hash::{hex, hex16, sha256};
use crate::islands::IslandTable;
use crate::settings::NavSettings;
use crate::world::{BakedAdtSpec, Generation, WorldSpec};

/// The `version` of both index files.
const INDEX_VERSION: u64 = 1;

/// The `format` of the nav index.
const NAV_FORMAT: &str = "wnav";

/// The `format` of the walk index.
const WALK_FORMAT: &str = "wwlk";

/// The `library` of the nav index: the navigation library, its version and the polygon reference width.
const LIBRARY: &str = "navmesh-rs 0.2.6 polyref64";

/// The `frame` of the nav index.
const FRAME: &str = "client-world-yd";

/// Largest sub-tile index plus one: an 8 by 8 grid.
const MAX_SUBTILES_PER_EDGE: u8 = 8;

/// First line of the canonical text of a generation.
const GENERATION_TAG: &str = "wnav-generation-v1";

/// One problem found while reading an index file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexProblem {
    /// JSON pointer of the offending value, `""` for the whole document.
    pub path: String,
    /// What is wrong, as a fixed text.
    pub problem: &'static str,
}

/// Why the bake of an ADT failed; one variant per `kind` string of the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// A sub-tile holds too many polygons or vertices (`tile_cap`).
    TileCap,
    /// The vertical range of a sub-tile does not fit the height grid (`vertical_span`).
    VerticalSpan,
    /// The bake needs more memory than allowed (`memory_cap`).
    MemoryCap,
    /// A link ends too far from its sub-tile (`link_out_of_reach`).
    LinkOutOfReach,
    /// A link found no polygon to attach to (`link_unattached`).
    LinkUnattached,
    /// A tile border could not be joined to its neighbor (`border_unlinked`).
    BorderUnlinked,
    /// The verify pass could not read back what was written (`reread`).
    Reread,
    /// Gathering the collision input failed (`gather`).
    Gather,
    /// The navigation library failed (`library`).
    Library,
    /// The collision input broke a rule (`input`).
    Input,
}

/// Every failure kind with its index string, in the order of the design.
const FAILURE_KINDS: [(FailureKind, &str); 10] = [
    (FailureKind::TileCap, "tile_cap"),
    (FailureKind::VerticalSpan, "vertical_span"),
    (FailureKind::MemoryCap, "memory_cap"),
    (FailureKind::LinkOutOfReach, "link_out_of_reach"),
    (FailureKind::LinkUnattached, "link_unattached"),
    (FailureKind::BorderUnlinked, "border_unlinked"),
    (FailureKind::Reread, "reread"),
    (FailureKind::Gather, "gather"),
    (FailureKind::Library, "library"),
    (FailureKind::Input, "input"),
];

impl FailureKind {
    /// The `kind` string of the index, such as `tile_cap`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        FAILURE_KINDS
            .iter()
            .find(|(kind, _)| *kind == self)
            .map_or("", |(_, name)| name)
    }

    /// The kind with the index string `name`.
    fn from_name(name: &str) -> Option<Self> {
        FAILURE_KINDS
            .iter()
            .find(|(_, known)| *known == name)
            .map(|(kind, _)| *kind)
    }
}

/// The failure of one ADT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdtFailure {
    /// Why the bake failed.
    pub kind: FailureKind,
    /// Column of the failing sub-tile, `None` when the failure is not a sub-tile's.
    pub sc: Option<u8>,
    /// Row of the failing sub-tile, `None` when the failure is not a sub-tile's.
    pub sr: Option<u8>,
    /// Free text; it never holds a path or a coordinate.
    pub detail: String,
}

/// One sub-tile of a baked ADT as the index lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexSubtile {
    /// Column inside the ADT.
    pub sc: u8,
    /// Row inside the ADT.
    pub sr: u8,
    /// Lowest height of the navmesh in the sub-tile, in yards.
    pub z_min: f32,
    /// Highest height of the navmesh in the sub-tile, in yards.
    pub z_max: f32,
    /// Polygons of the sub-tile.
    pub polys: u32,
}

/// A baked ADT of the index.
#[derive(Clone, Debug, PartialEq)]
pub struct BakedAdt {
    /// File name under the map folder, `t/{ax:02}_{ay:02}-{hex16(sha256)}.wnav`.
    pub file: String,
    /// Size of the file in bytes.
    pub bytes: u64,
    /// SHA-256 of the file.
    pub sha256: [u8; 32],
    /// Polygons of the ADT.
    pub polys: u32,
    /// The non-empty sub-tiles, non-empty list sorted by `(sr, sc)`.
    pub subtiles: Vec<IndexSubtile>,
    /// Ids of the links with an end in the ADT, sorted.
    pub links: Vec<u32>,
}

/// What the last bake did with an ADT.
#[derive(Clone, Debug, PartialEq)]
pub enum AdtStatus {
    /// The ADT was baked into a file.
    Baked(BakedAdt),
    /// The ADT has nothing to walk on.
    Empty,
    /// The bake failed.
    Failed(AdtFailure),
    /// The ADT was never baked.
    Pending,
}

impl AdtStatus {
    /// The `status` string of the index.
    fn name(&self) -> &'static str {
        match self {
            Self::Baked(_) => "baked",
            Self::Empty => "empty",
            Self::Failed(_) => "failed",
            Self::Pending => "pending",
        }
    }
}

/// One ADT of the map's WDT.
#[derive(Clone, Debug, PartialEq)]
pub struct AdtEntry {
    /// Column in the 64 by 64 grid.
    pub ax: u8,
    /// Row in the 64 by 64 grid.
    pub ay: u8,
    /// The input hash of the bake: required for `baked` and `empty`, optional for `failed` and `pending`.
    pub input_hash: Option<[u8; 16]>,
    /// What the bake did.
    pub status: AdtStatus,
}

/// The `WISL` file the index names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IslandsRef {
    /// File name under the map folder, `islands-{hex16(sha256)}.wisl`.
    pub file: String,
    /// Size of the file in bytes.
    pub bytes: u64,
    /// SHA-256 of the file.
    pub sha256: [u8; 32],
    /// Number of islands.
    pub count: u32,
}

/// The `WHPA` v1 hierarchical pathfinding file the index names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhpaRef {
    /// File name under the map folder, `hpa-{hex16(sha256)}.whpa`.
    pub file: String,
    /// Size of the file in bytes.
    pub bytes: u64,
    /// SHA-256 of the file.
    pub sha256: [u8; 32],
    /// Number of portal nodes.
    pub portals: u32,
    /// Number of hierarchical edges.
    pub edges: u32,
}

/// An off-mesh link baked into at least one baked ADT.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexLink {
    /// Id of the link.
    pub link_id: u32,
    /// Geometry hash as 16 lowercase hexadecimal characters.
    pub geometry_hash: String,
    /// End `a` in frame F.
    pub a: WorldPoint,
    /// End `b` in frame F.
    pub b: WorldPoint,
    /// Attach radius in yards.
    pub radius_yd: f32,
    /// Whether the link can be taken from `b` to `a`.
    pub bidirectional: bool,
    /// 3D distance between the ends in yards.
    pub length_yd: f32,
    /// The ADTs holding an end, non-empty and sorted by `(ay, ax)`.
    pub adts: Vec<AdtKey>,
}

/// The nav `index.json` of one map.
///
/// `version`, `format`, `library`, `frame` and `areas` are constants: they are written from code and checked when
/// reading. `mapId` must equal the name of the folder holding the file; reading cannot see the path, so the caller
/// checks it.
#[derive(Clone, Debug, PartialEq)]
pub struct NavIndex {
    /// Map id.
    pub map_id: u32,
    /// The generation, equal to [`NavIndex::compute_generation`].
    pub generation: Generation,
    /// Hash of the bake settings.
    pub settings_hash: u64,
    /// The bake settings, informational: readers compare the hash.
    pub settings: NavSettings,
    /// Lowest `z_min` of all sub-tiles of baked ADTs, 0 when none is baked.
    pub z_min: f32,
    /// Highest `z_max` of all sub-tiles of baked ADTs, 0 when none is baked.
    pub z_max: f32,
    /// The islands file.
    pub islands: IslandsRef,
    /// The optional hierarchical pathfinding (`WHPA` v1) file.
    pub whpa: Option<WhpaRef>,
    /// Every ADT of the map's WDT once, sorted by `(ay, ax)`.
    pub adts: Vec<AdtEntry>,
    /// Every curated link baked into a baked ADT, sorted by id.
    pub links: Vec<IndexLink>,
    /// The `trace_id` of the bake run, 32 lowercase hexadecimal characters.
    pub bake_trace_id: String,
}

/// The nav status of the ADT a walk cell belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellStatus {
    /// The ADT is baked.
    Baked,
    /// The ADT is empty.
    Empty,
    /// The ADT failed.
    Failed,
    /// The ADT was never baked.
    Pending,
}

/// Every cell status with its index string.
const CELL_STATUSES: [(CellStatus, &str); 4] = [
    (CellStatus::Baked, "baked"),
    (CellStatus::Empty, "empty"),
    (CellStatus::Failed, "failed"),
    (CellStatus::Pending, "pending"),
];

impl CellStatus {
    /// The `status` string of the index.
    fn name(self) -> &'static str {
        CELL_STATUSES
            .iter()
            .find(|(status, _)| *status == self)
            .map_or("", |(_, name)| name)
    }

    /// The status with the index string `name`.
    fn from_name(name: &str) -> Option<Self> {
        CELL_STATUSES
            .iter()
            .find(|(_, known)| *known == name)
            .map(|(status, _)| *status)
    }

    /// Whether a cell of this status has a file.
    fn has_file(self) -> bool {
        matches!(self, Self::Baked | Self::Empty)
    }
}

/// The `WWLK` file of a walk cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkFile {
    /// File name under the walk folder, `{wx}_{wy}-{hex16(sha256)}.wwlk`.
    pub name: String,
    /// Size of the file in bytes.
    pub bytes: u64,
    /// SHA-256 of the file.
    pub sha256: [u8; 32],
}

/// One cell of the walk index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkCell {
    /// Walk cell column.
    pub wx: u16,
    /// Walk cell row.
    pub wy: u16,
    /// Column of the ADT the cell belongs to.
    pub ax: u8,
    /// Row of the ADT the cell belongs to.
    pub ay: u8,
    /// The nav status of the same ADT.
    pub status: CellStatus,
    /// The file, present for `baked` and `empty` cells only.
    pub file: Option<WalkFile>,
}

/// The walk `index.json` of one map, at `walk/v1/{mapId}/index.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkIndex {
    /// Map id.
    pub map_id: u32,
    /// The generation of the nav index the walk files were built from.
    pub nav_generation: Generation,
    /// Hash of the bake settings.
    pub settings_hash: u64,
    /// The cells sorted by `(wy, wx)`.
    pub cells: Vec<WalkCell>,
}

// ---------------------------------------------------------------------------------------------------------------
// Writing

/// A JSON object from `pairs`, inserted in ascending key order.
fn object(mut pairs: Vec<(&str, Value)>) -> Value {
    pairs.sort_by(|left, right| left.0.cmp(right.0));
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert(key.to_string(), value);
    }
    Value::Object(map)
}

/// A JSON number from an `f32`, widened exactly; a non-finite value becomes `null`, which no reader accepts.
fn float(value: f32) -> Value {
    Number::from_f64(f64::from(value)).map_or(Value::Null, Value::Number)
}

/// The compact canonical bytes of `value` with one trailing newline.
fn canonical_bytes(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// A JSON array of `f32` numbers.
fn point_value(point: &WorldPoint) -> Value {
    Value::Array(vec![float(point.x), float(point.y), float(point.z)])
}

/// The `defaultCost` of an area row as the index writes it.
fn default_cost_value(cost: DefaultCost) -> Value {
    match cost {
        DefaultCost::NotApplicable => Value::Null,
        DefaultCost::Fixed(factor) => float(factor),
        DefaultCost::GroundOverSwim => Value::from("ground/swim"),
        DefaultCost::SteepFactor => Value::from("steepFactor"),
    }
}

/// The `areas` array: the eight rows of the area table.
fn areas_value() -> Value {
    let rows = AREAS
        .iter()
        .map(|row| {
            object(vec![
                ("id", Value::from(row.area as u8)),
                ("name", Value::from(row.name)),
                ("flag", Value::from(row.flag)),
                ("defaultCost", default_cost_value(row.default_cost)),
                ("defaultExcluded", Value::from(row.default_excluded)),
            ])
        })
        .collect();
    Value::Array(rows)
}

/// The `border_cells` of the settings: the agent radius plus the 3 cells of margin.
fn border_cells(settings: &NavSettings) -> u32 {
    u32::from(settings.agent_radius_cells) + 3
}

/// The `settings` object.
fn settings_value(settings: &NavSettings) -> Value {
    let cell_size = Number::from_f64(settings.cell_size_yd()).map_or(Value::Null, Value::Number);
    object(vec![
        ("cellsPerAdt", Value::from(settings.cells_per_adt)),
        ("subtilesPerAdt", Value::from(settings.subtiles_per_adt)),
        ("cellSizeYd", cell_size),
        ("cellHeightYd", float(settings.cell_height_yd)),
        ("agentRadiusCells", Value::from(settings.agent_radius_cells)),
        ("agentHeightCells", Value::from(settings.agent_height_cells)),
        ("climbCells", Value::from(settings.climb_cells)),
        ("maxSlopeDeg", float(settings.max_slope_deg)),
        ("steepFromDeg", float(settings.steep_from_deg)),
        ("maxEdgeLenCells", Value::from(settings.max_edge_len_cells)),
        (
            "maxSimplificationError",
            float(settings.max_simplification_error),
        ),
        (
            "minRegionAreaCells",
            Value::from(settings.min_region_area_cells),
        ),
        (
            "mergeRegionAreaCells",
            Value::from(settings.merge_region_area_cells),
        ),
        ("maxVertsPerPoly", Value::from(settings.max_verts_per_poly)),
        (
            "detailSampleDistCells",
            float(settings.detail_sample_dist_cells),
        ),
        (
            "detailSampleMaxErrorYd",
            float(settings.detail_sample_max_error_yd),
        ),
        ("borderCells", Value::from(border_cells(settings))),
        ("surfaceMinDepthYd", float(settings.surface_min_depth_yd)),
        ("deepFromDepthYd", float(settings.deep_from_depth_yd)),
        ("indoorBits", Value::from(settings.indoor_bits)),
        ("surfaceBiasYd", float(settings.surface_bias_yd())),
    ])
}

/// The `islands` object.
fn islands_value(islands: &IslandsRef) -> Value {
    object(vec![
        ("file", Value::from(islands.file.as_str())),
        ("bytes", Value::from(islands.bytes)),
        ("sha256", Value::from(hex(&islands.sha256))),
        ("count", Value::from(islands.count)),
    ])
}

/// The `whpa` object.
fn whpa_value(whpa: &WhpaRef) -> Value {
    object(vec![
        ("file", Value::from(whpa.file.as_str())),
        ("bytes", Value::from(whpa.bytes)),
        ("sha256", Value::from(hex(&whpa.sha256))),
        ("portals", Value::from(whpa.portals)),
        ("edges", Value::from(whpa.edges)),
    ])
}

/// One sub-tile of a baked ADT.
fn subtile_value(subtile: &IndexSubtile) -> Value {
    object(vec![
        ("sc", Value::from(subtile.sc)),
        ("sr", Value::from(subtile.sr)),
        ("zMin", float(subtile.z_min)),
        ("zMax", float(subtile.z_max)),
        ("polys", Value::from(subtile.polys)),
    ])
}

/// The fields that depend on the status of an ADT entry.
fn status_pairs(status: &AdtStatus) -> Vec<(&'static str, Value)> {
    match status {
        AdtStatus::Baked(baked) => vec![
            ("file", Value::from(baked.file.as_str())),
            ("bytes", Value::from(baked.bytes)),
            ("sha256", Value::from(hex(&baked.sha256))),
            ("polys", Value::from(baked.polys)),
            (
                "subtiles",
                Value::Array(baked.subtiles.iter().map(subtile_value).collect()),
            ),
            (
                "links",
                Value::Array(baked.links.iter().map(|id| Value::from(*id)).collect()),
            ),
        ],
        AdtStatus::Failed(failure) => {
            let error = object(vec![
                ("kind", Value::from(failure.kind.as_str())),
                ("sc", failure.sc.map_or(Value::Null, Value::from)),
                ("sr", failure.sr.map_or(Value::Null, Value::from)),
                ("detail", Value::from(failure.detail.as_str())),
            ]);
            vec![("error", error)]
        }
        AdtStatus::Empty | AdtStatus::Pending => Vec::new(),
    }
}

/// One entry of `adts`.
fn adt_value(entry: &AdtEntry) -> Value {
    let needs_hash = matches!(entry.status, AdtStatus::Baked(_) | AdtStatus::Empty);
    debug_assert!(
        !needs_hash || entry.input_hash.is_some(),
        "a baked or empty ADT entry needs an input hash"
    );
    let mut pairs = status_pairs(&entry.status);
    pairs.push(("ax", Value::from(entry.ax)));
    pairs.push(("ay", Value::from(entry.ay)));
    pairs.push(("status", Value::from(entry.status.name())));
    if let Some(hash) = &entry.input_hash {
        pairs.push(("inputHash", Value::from(hex(hash))));
    }
    object(pairs)
}

/// One entry of `links`.
fn link_value(link: &IndexLink) -> Value {
    let adts = link
        .adts
        .iter()
        .map(|adt| Value::Array(vec![Value::from(adt.ax), Value::from(adt.ay)]))
        .collect();
    object(vec![
        ("linkId", Value::from(link.link_id)),
        ("geometryHash", Value::from(link.geometry_hash.as_str())),
        ("a", point_value(&link.a)),
        ("b", point_value(&link.b)),
        ("radiusYd", float(link.radius_yd)),
        ("bidirectional", Value::from(link.bidirectional)),
        ("lengthYd", float(link.length_yd)),
        ("adts", Value::Array(adts)),
    ])
}

/// The sort key of an ADT: row first, then column.
fn row_major(adt: AdtKey) -> (u8, u8) {
    (adt.ay, adt.ax)
}

/// The file name of a baked ADT.
fn wnav_file_name(ax: u8, ay: u8, sha: &[u8; 32]) -> String {
    format!("t/{ax:02}_{ay:02}-{}.wnav", hex16(sha))
}

/// The file name of the islands file.
fn islands_file_name(sha: &[u8; 32]) -> String {
    format!("islands-{}.wisl", hex16(sha))
}

/// The file name of the hierarchical pathfinding file.
fn whpa_file_name(sha: &[u8; 32]) -> String {
    format!("hpa-{}.whpa", hex16(sha))
}

/// The file name of a walk cell.
fn wwlk_file_name(wx: u16, wy: u16, sha: &[u8; 32]) -> String {
    format!("{wx}_{wy}-{}.wwlk", hex16(sha))
}

impl NavIndex {
    /// The canonical JSON of the index: sorted keys, compact, one trailing newline. `NavIndex::parse` of the result
    /// gives back an equal index, and two calls on one index give the same bytes.
    #[must_use]
    pub fn to_json_bytes(&self) -> Vec<u8> {
        let adts = self.adts.iter().map(adt_value).collect();
        let links = self.links.iter().map(link_value).collect();
        let mut pairs = vec![
            ("version", Value::from(INDEX_VERSION)),
            ("format", Value::from(NAV_FORMAT)),
            ("mapId", Value::from(self.map_id)),
            ("generation", Value::from(self.generation.to_hex())),
            (
                "settingsHash",
                Value::from(format!("{:016x}", self.settings_hash)),
            ),
            ("library", Value::from(LIBRARY)),
            ("frame", Value::from(FRAME)),
            ("settings", settings_value(&self.settings)),
            ("areas", areas_value()),
            ("zMin", float(self.z_min)),
            ("zMax", float(self.z_max)),
            ("islands", islands_value(&self.islands)),
            ("adts", Value::Array(adts)),
            ("links", Value::Array(links)),
            ("bakeTraceId", Value::from(self.bake_trace_id.as_str())),
        ];
        if let Some(whpa) = &self.whpa {
            pairs.push(("whpa", whpa_value(whpa)));
        }
        let root = object(pairs);
        canonical_bytes(&root)
    }

    /// The generation of the content: the first 8 bytes of the SHA-256 of the canonical text
    ///
    /// ```text
    /// wnav-generation-v1
    /// map {mapId}
    /// settings {settingsHash}
    /// adt {ax} {ay} {status} {sha256 or -}     one line per ADT, sorted by (ay, ax)
    /// link {linkId} {geometryHash}             one line per link, sorted by linkId
    /// islands {islands.sha256}
    /// whpa {whpa.sha256}                       omitted when whpa is absent
    /// ```
    ///
    /// Every line ends with `\n`, numbers are decimal without padding, hashes are lowercase hexadecimal. The result
    /// does not depend on the order of `adts` and `links`, and it ignores `generation` itself.
    #[must_use]
    pub fn compute_generation(&self) -> Generation {
        let mut by_adt: Vec<&AdtEntry> = self.adts.iter().collect();
        by_adt.sort_by_key(|entry| (entry.ay, entry.ax));
        let mut by_id: Vec<&IndexLink> = self.links.iter().collect();
        by_id.sort_by_key(|link| link.link_id);

        let mut lines = vec![
            GENERATION_TAG.to_string(),
            format!("map {}", self.map_id),
            format!("settings {:016x}", self.settings_hash),
        ];
        for entry in by_adt {
            let sha = match &entry.status {
                AdtStatus::Baked(baked) => hex(&baked.sha256),
                AdtStatus::Empty | AdtStatus::Failed(_) | AdtStatus::Pending => "-".to_string(),
            };
            lines.push(format!(
                "adt {} {} {} {sha}",
                entry.ax,
                entry.ay,
                entry.status.name()
            ));
        }
        for link in by_id {
            lines.push(format!("link {} {}", link.link_id, link.geometry_hash));
        }
        lines.push(format!("islands {}", hex(&self.islands.sha256)));
        if let Some(whpa) = &self.whpa {
            lines.push(format!("whpa {}", hex(&whpa.sha256)));
        }
        let mut text = String::new();
        for line in &lines {
            text.push_str(line);
            text.push('\n');
        }

        let digest = sha256(text.as_bytes());
        let mut first = [0u8; 8];
        first.copy_from_slice(&digest[..8]);
        Generation(u64::from_be_bytes(first))
    }

    /// Everything a world needs from this generation, with the islands read from `islands_bytes`.
    ///
    /// The bake settings are the product settings whose hash is `settingsHash`. Every `baked` ADT becomes a baked
    /// entry of the spec with the sub-tiles the index lists, and the islands table gets those sub-tiles in place.
    ///
    /// # Arguments
    /// `islands_bytes` is the `WISL` file the index names; the caller checks its size and SHA-256 against
    /// [`NavIndex::islands`].
    ///
    /// # Errors
    /// `NavError::SettingsMismatch` when no product setting has the hash of the index (the index was baked with
    /// settings this build does not know); the errors of [`IslandTable::decode`]; `NavError::BadLayout` when the
    /// islands have no record of a baked ADT or a record that disagrees with the index in the number of sub-tiles or
    /// polygons.
    pub fn world_spec(&self, islands_bytes: &[u8]) -> Result<WorldSpec, NavError> {
        let settings =
            NavSettings::product_with_hash(self.settings_hash).ok_or(NavError::SettingsMismatch)?;
        let mut islands = IslandTable::decode(islands_bytes, self.map_id, self.settings_hash)?;
        let mut baked = Vec::new();
        for entry in &self.adts {
            let AdtStatus::Baked(file) = &entry.status else {
                continue;
            };
            let adt = AdtKey {
                ax: entry.ax,
                ay: entry.ay,
            };
            let placed: Vec<(u8, u8, u32)> = file
                .subtiles
                .iter()
                .map(|subtile| (subtile.sc, subtile.sr, subtile.polys))
                .collect();
            islands.rebind(adt, &placed)?;
            baked.push(BakedAdtSpec {
                adt,
                sha256: file.sha256,
                subtiles: file
                    .subtiles
                    .iter()
                    .map(|subtile| (subtile.sc, subtile.sr))
                    .collect(),
            });
        }
        Ok(WorldSpec {
            map_id: self.map_id,
            settings,
            generation: self.generation,
            z_min: self.z_min,
            z_max: self.z_max,
            baked,
            islands,
        })
    }
}

impl WalkIndex {
    /// The canonical JSON of the index: sorted keys, compact, one trailing newline. `WalkIndex::parse` of the result
    /// gives back an equal index, and two calls on one index give the same bytes.
    #[must_use]
    pub fn to_json_bytes(&self) -> Vec<u8> {
        let cells = self
            .cells
            .iter()
            .map(|cell| {
                let mut pairs = vec![
                    ("wx", Value::from(cell.wx)),
                    ("wy", Value::from(cell.wy)),
                    ("ax", Value::from(cell.ax)),
                    ("ay", Value::from(cell.ay)),
                    ("status", Value::from(cell.status.name())),
                ];
                if let Some(file) = &cell.file {
                    pairs.push(("file", Value::from(file.name.as_str())));
                    pairs.push(("bytes", Value::from(file.bytes)));
                    pairs.push(("sha256", Value::from(hex(&file.sha256))));
                }
                object(pairs)
            })
            .collect();
        let root = object(vec![
            ("version", Value::from(INDEX_VERSION)),
            ("format", Value::from(WALK_FORMAT)),
            ("mapId", Value::from(self.map_id)),
            ("navGeneration", Value::from(self.nav_generation.to_hex())),
            (
                "settingsHash",
                Value::from(format!("{:016x}", self.settings_hash)),
            ),
            ("cells", Value::Array(cells)),
        ]);
        canonical_bytes(&root)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Reading

/// The JSON pointer of member `key` of the value at `path`.
fn join(path: &str, key: &str) -> String {
    format!("{path}/{key}")
}

/// The bytes of `text` when it is exactly `2 * N` lowercase hexadecimal characters.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (slot, pair) in out.iter_mut().zip(digits.chunks_exact(2)) {
        let high = nibble(pair[0])?;
        let low = nibble(pair[1])?;
        *slot = (high << 4) | low;
    }
    Some(out)
}

/// The value of a lowercase hexadecimal digit.
fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

/// An `f64` read from JSON as an `f32`, `None` when it does not fit.
fn narrow(value: f64) -> Option<f32> {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "values are written from an f32, so the cast is exact; an out-of-range value becomes infinite and is refused"
    )]
    let narrowed = value as f32;
    narrowed.is_finite().then_some(narrowed)
}

/// Collects the problems of one read.
#[derive(Default)]
struct Reader {
    /// The problems found so far, in reading order.
    problems: Vec<IndexProblem>,
}

impl Reader {
    /// Records a problem at `path`.
    fn add(&mut self, path: &str, problem: &'static str) {
        self.problems.push(IndexProblem {
            path: path.to_string(),
            problem,
        });
    }

    /// The value as an object, or a problem.
    fn object<'a>(&mut self, value: &'a Value, path: &str) -> Option<&'a Map<String, Value>> {
        let found = value.as_object();
        if found.is_none() {
            self.add(path, "must be an object");
        }
        found
    }

    /// The value as an array, or a problem.
    fn array<'a>(&mut self, value: &'a Value, path: &str) -> Option<&'a Vec<Value>> {
        let found = value.as_array();
        if found.is_none() {
            self.add(path, "must be an array");
        }
        found
    }

    /// Member `key` of `obj`, or a problem when it is missing.
    fn member<'a>(
        &mut self,
        obj: &'a Map<String, Value>,
        path: &str,
        key: &str,
    ) -> Option<&'a Value> {
        let found = obj.get(key);
        if found.is_none() {
            self.add(&join(path, key), "missing field");
        }
        found
    }

    /// An unsigned integer that fits `T`.
    fn uint_value<T: TryFrom<u64>>(&mut self, value: &Value, at: &str) -> Option<T> {
        let Some(number) = value.as_u64() else {
            self.add(at, "must be an unsigned integer");
            return None;
        };
        let converted = T::try_from(number).ok();
        if converted.is_none() {
            self.add(at, "out of range");
        }
        converted
    }

    /// Member `key` as an unsigned integer that fits `T`.
    fn uint<T: TryFrom<u64>>(
        &mut self,
        obj: &Map<String, Value>,
        path: &str,
        key: &str,
    ) -> Option<T> {
        let value = self.member(obj, path, key)?;
        self.uint_value(value, &join(path, key))
    }

    /// A finite number that fits an `f32`.
    fn float_value(&mut self, value: &Value, at: &str) -> Option<f32> {
        let Some(number) = value.as_f64() else {
            self.add(at, "must be a number");
            return None;
        };
        let narrowed = narrow(number);
        if narrowed.is_none() {
            self.add(at, "out of range");
        }
        narrowed
    }

    /// Member `key` as a finite number that fits an `f32`.
    fn float(&mut self, obj: &Map<String, Value>, path: &str, key: &str) -> Option<f32> {
        let value = self.member(obj, path, key)?;
        self.float_value(value, &join(path, key))
    }

    /// Member `key` as a number whose value is not needed.
    fn number(&mut self, obj: &Map<String, Value>, path: &str, key: &str) -> Option<()> {
        let value = self.member(obj, path, key)?;
        if !value.is_number() {
            self.add(&join(path, key), "must be a number");
            return None;
        }
        Some(())
    }

    /// Member `key` as a boolean.
    fn flag(&mut self, obj: &Map<String, Value>, path: &str, key: &str) -> Option<bool> {
        let value = self.member(obj, path, key)?;
        let found = value.as_bool();
        if found.is_none() {
            self.add(&join(path, key), "must be a boolean");
        }
        found
    }

    /// Member `key` as text.
    fn text<'a>(&mut self, obj: &'a Map<String, Value>, path: &str, key: &str) -> Option<&'a str> {
        let value = self.member(obj, path, key)?;
        let found = value.as_str();
        if found.is_none() {
            self.add(&join(path, key), "must be a string");
        }
        found
    }

    /// Member `key` as lowercase hexadecimal text of exactly `N` bytes.
    fn hex<const N: usize>(
        &mut self,
        obj: &Map<String, Value>,
        path: &str,
        key: &str,
    ) -> Option<[u8; N]> {
        let text = self.text(obj, path, key)?;
        let bytes = unhex::<N>(text);
        if bytes.is_none() {
            self.add(
                &join(path, key),
                "must be lowercase hex of the right length",
            );
        }
        bytes
    }

    /// Member `key` as exactly the text `expected`.
    fn constant_text(&mut self, obj: &Map<String, Value>, path: &str, key: &str, expected: &str) {
        if let Some(text) = self.text(obj, path, key) {
            if text != expected {
                self.add(&join(path, key), "unexpected value");
            }
        }
    }

    /// Member `key` as exactly the number `expected`.
    fn constant_uint(&mut self, obj: &Map<String, Value>, path: &str, key: &str, expected: u64) {
        let Some(value) = self.member(obj, path, key) else {
            return;
        };
        if value.as_u64() != Some(expected) {
            self.add(&join(path, key), "unexpected value");
        }
    }

    /// Member `key` as a 16-character lowercase hexadecimal number.
    fn hex16(&mut self, obj: &Map<String, Value>, path: &str, key: &str) -> Option<u64> {
        let bytes = self.hex::<8>(obj, path, key)?;
        Some(u64::from_be_bytes(bytes))
    }

    /// Member `key` as a point of three numbers.
    fn point(&mut self, obj: &Map<String, Value>, path: &str, key: &str) -> Option<WorldPoint> {
        let value = self.member(obj, path, key)?;
        let at = join(path, key);
        let items = self.array(value, &at)?;
        if items.len() != 3 {
            self.add(&at, "must have three numbers");
            return None;
        }
        let x = self.float_value(&items[0], &join(&at, "0"));
        let y = self.float_value(&items[1], &join(&at, "1"));
        let z = self.float_value(&items[2], &join(&at, "2"));
        Some(WorldPoint {
            x: x?,
            y: y?,
            z: z?,
        })
    }

    /// An ADT key from two members of `obj`.
    fn adt_key(&mut self, obj: &Map<String, Value>, path: &str) -> Option<AdtKey> {
        let ax: Option<u8> = self.uint(obj, path, "ax");
        let ay: Option<u8> = self.uint(obj, path, "ay");
        self.checked_adt(ax?, ay?, path)
    }

    /// The ADT `(ax, ay)`, or a problem when an index is above 63.
    fn checked_adt(&mut self, ax: u8, ay: u8, path: &str) -> Option<AdtKey> {
        let key = AdtKey::new(ax, ay).ok();
        if key.is_none() {
            self.add(path, "ADT index above 63");
        }
        key
    }

    /// Reads the three header members that both index files share.
    fn header(
        &mut self,
        obj: &Map<String, Value>,
        format: &str,
        generation_key: Option<&str>,
    ) -> (Option<u32>, Option<u64>, Option<Generation>) {
        self.constant_uint(obj, "", "version", INDEX_VERSION);
        self.constant_text(obj, "", "format", format);
        let map_id = self.uint(obj, "", "mapId");
        let settings_hash = self.hex16(obj, "", "settingsHash");
        let generation = generation_key
            .and_then(|key| self.hex16(obj, "", key))
            .map(Generation);
        (map_id, settings_hash, generation)
    }
}

/// The document as an object, or the single problem that stops the read.
fn open(bytes: &[u8], reader: &mut Reader) -> Option<Value> {
    let parsed: Result<Value, _> = serde_json::from_slice(bytes);
    let Ok(value) = parsed else {
        reader.add("", "not valid JSON");
        return None;
    };
    Some(value)
}

/// The problems of a read, or the value when there are none.
fn finish<T>(reader: Reader, parsed: Option<T>) -> Result<T, Vec<IndexProblem>> {
    match parsed {
        Some(value) if reader.problems.is_empty() => Ok(value),
        _ => Err(reader.problems),
    }
}

/// The `settings` object.
fn read_settings(reader: &mut Reader, value: &Value, path: &str) -> Option<NavSettings> {
    let obj = reader.object(value, path)?;
    let cells_per_adt = reader.uint(obj, path, "cellsPerAdt");
    let subtiles_per_adt = reader.uint(obj, path, "subtilesPerAdt");
    let cell_height_yd = reader.float(obj, path, "cellHeightYd");
    let agent_radius_cells = reader.uint(obj, path, "agentRadiusCells");
    let agent_height_cells = reader.uint(obj, path, "agentHeightCells");
    let climb_cells = reader.uint(obj, path, "climbCells");
    let max_slope_deg = reader.float(obj, path, "maxSlopeDeg");
    let steep_from_deg = reader.float(obj, path, "steepFromDeg");
    let max_edge_len_cells = reader.uint(obj, path, "maxEdgeLenCells");
    let max_simplification_error = reader.float(obj, path, "maxSimplificationError");
    let min_region_area_cells = reader.uint(obj, path, "minRegionAreaCells");
    let merge_region_area_cells = reader.uint(obj, path, "mergeRegionAreaCells");
    let max_verts_per_poly = reader.uint(obj, path, "maxVertsPerPoly");
    let detail_sample_dist_cells = reader.float(obj, path, "detailSampleDistCells");
    let detail_sample_max_error_yd = reader.float(obj, path, "detailSampleMaxErrorYd");
    let surface_min_depth_yd = reader.float(obj, path, "surfaceMinDepthYd");
    let deep_from_depth_yd = reader.float(obj, path, "deepFromDepthYd");
    let indoor_bits = reader.flag(obj, path, "indoorBits");
    let derived = [
        reader.number(obj, path, "cellSizeYd"),
        reader.number(obj, path, "borderCells"),
        reader.number(obj, path, "surfaceBiasYd"),
    ];
    let has_derived = derived.iter().all(Option::is_some);
    let settings = NavSettings {
        cells_per_adt: cells_per_adt?,
        subtiles_per_adt: subtiles_per_adt?,
        cell_height_yd: cell_height_yd?,
        agent_radius_cells: agent_radius_cells?,
        agent_height_cells: agent_height_cells?,
        climb_cells: climb_cells?,
        max_slope_deg: max_slope_deg?,
        steep_from_deg: steep_from_deg?,
        max_edge_len_cells: max_edge_len_cells?,
        max_simplification_error: max_simplification_error?,
        min_region_area_cells: min_region_area_cells?,
        merge_region_area_cells: merge_region_area_cells?,
        max_verts_per_poly: max_verts_per_poly?,
        detail_sample_dist_cells: detail_sample_dist_cells?,
        detail_sample_max_error_yd: detail_sample_max_error_yd?,
        surface_min_depth_yd: surface_min_depth_yd?,
        deep_from_depth_yd: deep_from_depth_yd?,
        indoor_bits: indoor_bits?,
    };
    has_derived.then_some(settings)
}

/// The `islands` object.
fn read_islands(reader: &mut Reader, value: &Value, path: &str) -> Option<IslandsRef> {
    let obj = reader.object(value, path)?;
    let file = reader.text(obj, path, "file");
    let bytes = reader.uint(obj, path, "bytes");
    let sha: Option<[u8; 32]> = reader.hex(obj, path, "sha256");
    let count = reader.uint(obj, path, "count");
    let (file, sha) = (file?, sha?);
    if file != islands_file_name(&sha) {
        reader.add(&join(path, "file"), "file name does not match sha256");
    }
    Some(IslandsRef {
        file: file.to_string(),
        bytes: bytes?,
        sha256: sha,
        count: count?,
    })
}

/// The optional `whpa` object; the outer `None` means a validation problem was recorded.
#[allow(
    clippy::option_option,
    reason = "the outer None is a problem already reported, the inner None is an absent whpa member"
)]
fn read_optional_whpa(reader: &mut Reader, root: &Map<String, Value>) -> Option<Option<WhpaRef>> {
    let Some(value) = root.get("whpa") else {
        return Some(None);
    };
    let path = "/whpa";
    let obj = reader.object(value, path)?;
    let file = reader.text(obj, path, "file");
    let bytes = reader.uint(obj, path, "bytes");
    let sha: Option<[u8; 32]> = reader.hex(obj, path, "sha256");
    let portals = reader.uint(obj, path, "portals");
    let edges = reader.uint(obj, path, "edges");
    let (file, sha) = (file?, sha?);
    if file != whpa_file_name(&sha) {
        reader.add(&join(path, "file"), "file name does not match sha256");
    }
    Some(Some(WhpaRef {
        file: file.to_string(),
        bytes: bytes?,
        sha256: sha,
        portals: portals?,
        edges: edges?,
    }))
}

/// The `error` object of a failed ADT.
fn read_failure(reader: &mut Reader, value: &Value, path: &str, k: u8) -> Option<AdtFailure> {
    let obj = reader.object(value, path)?;
    let name = reader.text(obj, path, "kind");
    let kind = name.and_then(FailureKind::from_name);
    if name.is_some() && kind.is_none() {
        reader.add(&join(path, "kind"), "unknown failure kind");
    }
    let sc = read_optional_subtile_index(reader, obj, path, "sc", k);
    let sr = read_optional_subtile_index(reader, obj, path, "sr", k);
    let detail = reader.text(obj, path, "detail");
    Some(AdtFailure {
        kind: kind?,
        sc: sc?,
        sr: sr?,
        detail: detail?.to_string(),
    })
}

/// A sub-tile index that is `null` or below `k`; the outer `None` is a problem already reported.
#[allow(
    clippy::option_option,
    reason = "the outer None is a problem already reported, the inner None is an absent value"
)]
fn read_optional_subtile_index(
    reader: &mut Reader,
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    k: u8,
) -> Option<Option<u8>> {
    let value = reader.member(obj, path, key)?;
    if value.is_null() {
        return Some(None);
    }
    let at = join(path, key);
    let index: u8 = reader.uint_value(value, &at)?;
    if index >= k {
        reader.add(&at, "sub-tile index not below k");
        return None;
    }
    Some(Some(index))
}

/// One sub-tile of a baked ADT.
fn read_subtile(reader: &mut Reader, value: &Value, path: &str, k: u8) -> Option<IndexSubtile> {
    let obj = reader.object(value, path)?;
    let sc: Option<u8> = reader.uint(obj, path, "sc");
    let sr: Option<u8> = reader.uint(obj, path, "sr");
    let z_min = reader.float(obj, path, "zMin");
    let z_max = reader.float(obj, path, "zMax");
    let polys = reader.uint(obj, path, "polys");
    for (index, key) in [(sc, "sc"), (sr, "sr")] {
        if index.is_some_and(|found| found >= k) {
            reader.add(&join(path, key), "sub-tile index not below k");
        }
    }
    Some(IndexSubtile {
        sc: sc?,
        sr: sr?,
        z_min: z_min?,
        z_max: z_max?,
        polys: polys?,
    })
}

/// The sub-tiles of a baked ADT: non-empty and strictly sorted by `(sr, sc)`.
fn read_subtiles(
    reader: &mut Reader,
    obj: &Map<String, Value>,
    path: &str,
    k: u8,
) -> Option<Vec<IndexSubtile>> {
    let value = reader.member(obj, path, "subtiles")?;
    let at = join(path, "subtiles");
    let items = reader.array(value, &at)?;
    if items.is_empty() {
        reader.add(&at, "must not be empty");
    }
    let mut subtiles = Vec::with_capacity(items.len());
    let mut complete = true;
    for (position, item) in items.iter().enumerate() {
        match read_subtile(reader, item, &format!("{at}/{position}"), k) {
            Some(subtile) => subtiles.push(subtile),
            None => complete = false,
        }
    }
    let is_sorted = subtiles
        .windows(2)
        .all(|pair| (pair[0].sr, pair[0].sc) < (pair[1].sr, pair[1].sc));
    if !is_sorted {
        reader.add(&at, "not sorted by (sr, sc) or repeated");
    }
    complete.then_some(subtiles)
}

/// A list of ids that must be strictly ascending.
fn read_link_ids(reader: &mut Reader, obj: &Map<String, Value>, path: &str) -> Option<Vec<u32>> {
    let value = reader.member(obj, path, "links")?;
    let at = join(path, "links");
    let items = reader.array(value, &at)?;
    let mut ids: Vec<u32> = Vec::with_capacity(items.len());
    let mut complete = true;
    for (position, item) in items.iter().enumerate() {
        match reader.uint_value(item, &format!("{at}/{position}")) {
            Some(id) => ids.push(id),
            None => complete = false,
        }
    }
    if !ids.windows(2).all(|pair| pair[0] < pair[1]) {
        reader.add(&at, "not sorted or repeated");
    }
    complete.then_some(ids)
}

/// The fields of a `baked` entry.
fn read_baked(
    reader: &mut Reader,
    obj: &Map<String, Value>,
    path: &str,
    key: AdtKey,
    k: u8,
) -> Option<(BakedAdt, Option<[u8; 16]>)> {
    let file = reader.text(obj, path, "file");
    let bytes = reader.uint(obj, path, "bytes");
    let sha: Option<[u8; 32]> = reader.hex(obj, path, "sha256");
    let input_hash = reader.hex::<16>(obj, path, "inputHash");
    let polys = reader.uint(obj, path, "polys");
    let subtiles = read_subtiles(reader, obj, path, k);
    let links = read_link_ids(reader, obj, path);
    let (file, sha) = (file?, sha?);
    if file != wnav_file_name(key.ax, key.ay, &sha) {
        reader.add(
            &join(path, "file"),
            "file name does not match the ADT and sha256",
        );
    }
    let baked = BakedAdt {
        file: file.to_string(),
        bytes: bytes?,
        sha256: sha,
        polys: polys?,
        subtiles: subtiles?,
        links: links?,
    };
    Some((baked, Some(input_hash?)))
}

/// One entry of `adts`.
fn read_adt(reader: &mut Reader, value: &Value, path: &str, k: u8) -> Option<AdtEntry> {
    let obj = reader.object(value, path)?;
    let key = reader.adt_key(obj, path);
    let name = reader.text(obj, path, "status");
    let (key, name) = (key?, name?);
    let at_status = join(path, "status");
    let (status, input_hash) = match name {
        "baked" => {
            let (baked, input_hash) = read_baked(reader, obj, path, key, k)?;
            (AdtStatus::Baked(baked), input_hash)
        }
        "empty" => (
            AdtStatus::Empty,
            Some(reader.hex::<16>(obj, path, "inputHash")?),
        ),
        "failed" => {
            let input_hash = read_optional_hash(reader, obj, path);
            let member = reader.member(obj, path, "error");
            let failure =
                member.and_then(|error| read_failure(reader, error, &join(path, "error"), k));
            (AdtStatus::Failed(failure?), input_hash?)
        }
        "pending" => (AdtStatus::Pending, read_optional_hash(reader, obj, path)?),
        _ => {
            reader.add(&at_status, "unknown status");
            return None;
        }
    };
    Some(AdtEntry {
        ax: key.ax,
        ay: key.ay,
        input_hash,
        status,
    })
}

/// An `inputHash` that may be absent; the outer `None` is a problem already reported.
#[allow(
    clippy::option_option,
    reason = "the outer None is a problem already reported, the inner None is an absent value"
)]
fn read_optional_hash(
    reader: &mut Reader,
    obj: &Map<String, Value>,
    path: &str,
) -> Option<Option<[u8; 16]>> {
    if obj.contains_key("inputHash") {
        return reader.hex::<16>(obj, path, "inputHash").map(Some);
    }
    Some(None)
}

/// The `adts` array: every entry read, then sorted and repeated entries reported.
fn read_adts(reader: &mut Reader, value: &Value, k: u8) -> Option<Vec<AdtEntry>> {
    let items = reader.array(value, "/adts")?;
    let mut entries = Vec::with_capacity(items.len());
    let mut complete = true;
    let mut previous: Option<(u8, u8)> = None;
    for (position, item) in items.iter().enumerate() {
        let path = format!("/adts/{position}");
        let Some(entry) = read_adt(reader, item, &path, k) else {
            complete = false;
            continue;
        };
        let order = (entry.ay, entry.ax);
        if let Some(before) = previous {
            if order == before {
                reader.add(&path, "duplicate ADT");
            } else if order < before {
                reader.add(&path, "adts not sorted by (ay, ax)");
            }
        }
        previous = Some(order);
        entries.push(entry);
    }
    complete.then_some(entries)
}

/// The ADT list of a link: non-empty, sorted by `(ay, ax)`, no repeats.
fn read_link_adts(
    reader: &mut Reader,
    obj: &Map<String, Value>,
    path: &str,
) -> Option<Vec<AdtKey>> {
    let value = reader.member(obj, path, "adts")?;
    let at = join(path, "adts");
    let items = reader.array(value, &at)?;
    if items.is_empty() {
        reader.add(&at, "must not be empty");
    }
    let mut adts = Vec::with_capacity(items.len());
    let mut complete = true;
    for (position, item) in items.iter().enumerate() {
        let here = format!("{at}/{position}");
        match read_adt_pair(reader, item, &here) {
            Some(adt) => adts.push(adt),
            None => complete = false,
        }
    }
    if !adts
        .windows(2)
        .all(|pair| row_major(pair[0]) < row_major(pair[1]))
    {
        reader.add(&at, "not sorted by (ay, ax) or repeated");
    }
    complete.then_some(adts)
}

/// An ADT written as `[ax, ay]`.
fn read_adt_pair(reader: &mut Reader, value: &Value, path: &str) -> Option<AdtKey> {
    let items = reader.array(value, path)?;
    if items.len() != 2 {
        reader.add(path, "must be [ax, ay]");
        return None;
    }
    let ax: Option<u8> = reader.uint_value(&items[0], &join(path, "0"));
    let ay: Option<u8> = reader.uint_value(&items[1], &join(path, "1"));
    reader.checked_adt(ax?, ay?, path)
}

/// One entry of `links`.
fn read_link(reader: &mut Reader, value: &Value, path: &str) -> Option<IndexLink> {
    let obj = reader.object(value, path)?;
    let link_id = reader.uint(obj, path, "linkId");
    let geometry_hash = reader.hex::<8>(obj, path, "geometryHash");
    let a = reader.point(obj, path, "a");
    let b = reader.point(obj, path, "b");
    let radius_yd = reader.float(obj, path, "radiusYd");
    let bidirectional = reader.flag(obj, path, "bidirectional");
    let length_yd = reader.float(obj, path, "lengthYd");
    let adts = read_link_adts(reader, obj, path);
    Some(IndexLink {
        link_id: link_id?,
        geometry_hash: hex(&geometry_hash?),
        a: a?,
        b: b?,
        radius_yd: radius_yd?,
        bidirectional: bidirectional?,
        length_yd: length_yd?,
        adts: adts?,
    })
}

/// The `links` array: strictly sorted by id.
fn read_links(reader: &mut Reader, value: &Value) -> Option<Vec<IndexLink>> {
    let items = reader.array(value, "/links")?;
    let mut links: Vec<IndexLink> = Vec::with_capacity(items.len());
    let mut complete = true;
    for (position, item) in items.iter().enumerate() {
        let path = format!("/links/{position}");
        let Some(link) = read_link(reader, item, &path) else {
            complete = false;
            continue;
        };
        if links
            .last()
            .is_some_and(|last| last.link_id >= link.link_id)
        {
            reader.add(&path, "links not sorted by linkId or repeated");
        }
        links.push(link);
    }
    complete.then_some(links)
}

/// The lowest `zMin` and highest `zMax` of the sub-tiles of the baked ADTs, `(0, 0)` when none is baked.
fn height_range(adts: &[AdtEntry]) -> (f32, f32) {
    let mut range: Option<(f32, f32)> = None;
    for entry in adts {
        let AdtStatus::Baked(baked) = &entry.status else {
            continue;
        };
        for subtile in &baked.subtiles {
            range = Some(match range {
                Some((low, high)) => (low.min(subtile.z_min), high.max(subtile.z_max)),
                None => (subtile.z_min, subtile.z_max),
            });
        }
    }
    range.unwrap_or((0.0, 0.0))
}

/// The members of the nav index read so far, before the cross-checks.
struct NavParts {
    /// Map id.
    map_id: Option<u32>,
    /// The generation as written.
    generation: Option<Generation>,
    /// The settings hash as written.
    settings_hash: Option<u64>,
    /// The settings object.
    settings: Option<NavSettings>,
    /// The `zMin` and `zMax` as written.
    z_range: (Option<f32>, Option<f32>),
    /// The islands file.
    islands: Option<IslandsRef>,
    /// The optional hierarchical pathfinding file (`Some(None)` when absent, `None` on parse error).
    #[allow(
        clippy::option_option,
        reason = "the outer None is a problem already reported, the inner None is an absent whpa member"
    )]
    whpa: Option<Option<WhpaRef>>,
    /// The ADT entries.
    adts: Option<Vec<AdtEntry>>,
    /// The links.
    links: Option<Vec<IndexLink>>,
    /// The bake trace id.
    bake_trace_id: Option<[u8; 16]>,
}

/// Reads every member of the nav index root.
fn read_nav_parts(reader: &mut Reader, root: &Map<String, Value>) -> NavParts {
    let (map_id, settings_hash, generation) = reader.header(root, NAV_FORMAT, Some("generation"));
    reader.constant_text(root, "", "library", LIBRARY);
    reader.constant_text(root, "", "frame", FRAME);
    let settings = reader
        .member(root, "", "settings")
        .and_then(|value| read_settings(reader, value, "/settings"));
    if let Some(areas) = reader.member(root, "", "areas") {
        if *areas != areas_value() {
            reader.add("/areas", "does not match the area table");
        }
    }
    let z_range = (
        reader.float(root, "", "zMin"),
        reader.float(root, "", "zMax"),
    );
    let islands = reader
        .member(root, "", "islands")
        .and_then(|value| read_islands(reader, value, "/islands"));
    let whpa = read_optional_whpa(reader, root);
    let k = settings.map_or(MAX_SUBTILES_PER_EDGE, |found| found.subtiles_per_adt);
    let adts = reader
        .member(root, "", "adts")
        .and_then(|value| read_adts(reader, value, k.min(MAX_SUBTILES_PER_EDGE)));
    let links = reader
        .member(root, "", "links")
        .and_then(|value| read_links(reader, value));
    let bake_trace_id = reader.hex::<16>(root, "", "bakeTraceId");
    NavParts {
        map_id,
        generation,
        settings_hash,
        settings,
        z_range,
        islands,
        whpa,
        adts,
        links,
        bake_trace_id,
    }
}

/// Checks the members that depend on each other: the settings against their hash, the height range against the
/// sub-tiles.
fn cross_check(reader: &mut Reader, parts: &NavParts) {
    if let (Some(settings), Some(hash)) = (&parts.settings, parts.settings_hash) {
        if settings.settings_hash() != hash {
            reader.add("/settings", "settings do not match settingsHash");
        }
    }
    if let (Some(adts), (Some(z_min), Some(z_max))) = (&parts.adts, parts.z_range) {
        let (low, high) = height_range(adts);
        if z_min.to_bits() != low.to_bits() {
            reader.add("/zMin", "not the lowest zMin of the baked sub-tiles");
        }
        if z_max.to_bits() != high.to_bits() {
            reader.add("/zMax", "not the highest zMax of the baked sub-tiles");
        }
    }
}

impl NavIndex {
    /// Reads and checks a nav `index.json`.
    ///
    /// The checks are the field rules of the format: the constants (`version` 1, `format` `wnav`, `library`,
    /// `frame`, the eight `areas`), the types and ranges of every field, lowercase hexadecimal of the right length,
    /// `adts` sorted by `(ay, ax)` without repeats, the per-status fields, the file names (which must be the names the
    /// writer derives from the hashes), the sorted `links`, a `settings` object that matches `settingsHash`, `zMin`
    /// and `zMax` equal to the extremes of the baked sub-tiles, and a `generation` equal to
    /// [`NavIndex::compute_generation`]. Members the format does not know are ignored.
    ///
    /// `mapId` is not compared with the folder the file was read from: the caller does.
    ///
    /// # Errors
    /// Every problem found, as a JSON pointer and a fixed text. The generation is compared only when every other
    /// check passed, because it is computed from the content.
    pub fn parse(bytes: &[u8]) -> Result<Self, Vec<IndexProblem>> {
        let mut reader = Reader::default();
        let parsed = open(bytes, &mut reader).and_then(|root| read_nav(&mut reader, &root));
        finish(reader, parsed)
    }
}

/// Reads the whole nav index from the parsed document.
fn read_nav(reader: &mut Reader, root: &Value) -> Option<NavIndex> {
    let obj = reader.object(root, "")?;
    let parts = read_nav_parts(reader, obj);
    cross_check(reader, &parts);
    let (z_min, z_max) = parts.z_range;
    let index = NavIndex {
        map_id: parts.map_id?,
        generation: parts.generation?,
        settings_hash: parts.settings_hash?,
        settings: parts.settings?,
        z_min: z_min?,
        z_max: z_max?,
        islands: parts.islands?,
        whpa: parts.whpa?,
        adts: parts.adts?,
        links: parts.links?,
        bake_trace_id: hex(&parts.bake_trace_id?),
    };
    if reader.problems.is_empty() && index.compute_generation() != index.generation {
        reader.add("/generation", "does not match the content");
    }
    Some(index)
}

/// One cell of the walk index.
fn read_cell(reader: &mut Reader, value: &Value, path: &str) -> Option<WalkCell> {
    let obj = reader.object(value, path)?;
    let wx: Option<u16> = reader.uint(obj, path, "wx");
    let wy: Option<u16> = reader.uint(obj, path, "wy");
    let adt = reader.adt_key(obj, path);
    let name = reader.text(obj, path, "status");
    let status = name.and_then(CellStatus::from_name);
    if name.is_some() && status.is_none() {
        reader.add(&join(path, "status"), "unknown status");
    }
    let (wx, wy, adt, status) = (wx?, wy?, adt?, status?);
    let file = if status.has_file() {
        read_walk_file(reader, obj, path, wx, wy)
    } else {
        Some(None)
    };
    Some(WalkCell {
        wx,
        wy,
        ax: adt.ax,
        ay: adt.ay,
        status,
        file: file?,
    })
}

/// The `file`, `bytes` and `sha256` of a cell that has a file.
#[allow(
    clippy::option_option,
    reason = "the outer None is a problem already reported, the inner None is an absent value"
)]
fn read_walk_file(
    reader: &mut Reader,
    obj: &Map<String, Value>,
    path: &str,
    wx: u16,
    wy: u16,
) -> Option<Option<WalkFile>> {
    let name = reader.text(obj, path, "file");
    let bytes = reader.uint(obj, path, "bytes");
    let sha: Option<[u8; 32]> = reader.hex(obj, path, "sha256");
    let (name, sha) = (name?, sha?);
    if name != wwlk_file_name(wx, wy, &sha) {
        reader.add(
            &join(path, "file"),
            "file name does not match the cell and sha256",
        );
    }
    Some(Some(WalkFile {
        name: name.to_string(),
        bytes: bytes?,
        sha256: sha,
    }))
}

/// Reads the whole walk index from the parsed document.
fn read_walk(reader: &mut Reader, root: &Value) -> Option<WalkIndex> {
    let obj = reader.object(root, "")?;
    let (map_id, settings_hash, nav_generation) =
        reader.header(obj, WALK_FORMAT, Some("navGeneration"));
    let items = reader
        .member(obj, "", "cells")
        .and_then(|value| reader.array(value, "/cells"));
    let mut cells: Vec<WalkCell> = Vec::new();
    let mut complete = true;
    for (position, item) in items.into_iter().flatten().enumerate() {
        let path = format!("/cells/{position}");
        let Some(cell) = read_cell(reader, item, &path) else {
            complete = false;
            continue;
        };
        if let Some(last) = cells.last() {
            let order = (cell.wy, cell.wx);
            let before = (last.wy, last.wx);
            if order == before {
                reader.add(&path, "duplicate cell");
            } else if order < before {
                reader.add(&path, "cells not sorted by (wy, wx)");
            }
        }
        cells.push(cell);
    }
    if !complete {
        return None;
    }
    Some(WalkIndex {
        map_id: map_id?,
        nav_generation: nav_generation?,
        settings_hash: settings_hash?,
        cells: items.map(|_| cells)?,
    })
}

impl WalkIndex {
    /// Reads and checks a walk `index.json`: `version` 1, `format` `wwlk`, the header members, and the cells sorted
    /// by `(wy, wx)` without repeats. A `baked` or `empty` cell must have `file`, `bytes` and `sha256`, with a file
    /// name equal to the one derived from the cell and the hash; a `failed` or `pending` cell has none of them
    /// (members the format does not know are ignored). The cell status is not compared with the nav index here.
    ///
    /// # Errors
    /// Every problem found, as a JSON pointer and a fixed text.
    pub fn parse(bytes: &[u8]) -> Result<Self, Vec<IndexProblem>> {
        let mut reader = Reader::default();
        let parsed = open(bytes, &mut reader).and_then(|root| read_walk(&mut reader, &root));
        finish(reader, parsed)
    }
}
