//! Command-line definition of `wowmap-import`, mirroring the Python importer's subcommands and flags.

use std::path::PathBuf;

use bakers::foliage::repack::DEFAULT_ZSTD_LEVEL;
use clap::{Args, Parser, Subcommand};

use crate::stages::buildings_chunks::BuildingsChunksArgs;
use crate::stages::foliage_lod0::FoliageLod0Args;
use crate::stages::npcs::NpcsArgs;
use crate::stages::npcs3d::Npcs3dArgs;
use crate::stages::route_data_db::RouteDataDbArgs;

/// Top-level command line.
#[derive(Debug, Parser)]
#[command(
    name = "wowmap-import",
    version,
    about = "Read the local WoW client (read-only) and build the map tiles."
)]
pub struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    pub command: Command,
}

/// The subcommands of `wowmap-import`. Every stage of the importer runs in Rust.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Import one map, or every known map, into the world pyramid.
    Terrain(MapScope),
    /// Rebuild `world/liquids.png` from root ADT `MH2O` chunks.
    Liquids(MapScope),
    /// Bake `world/maelstrom.png` from the local client's Maelstrom whirlpool BLP textures.
    Maelstrom(MaelstromArgs),
    /// Bake Terrain-RGB elevation tiles (`z7..z0`) from root ADT heights.
    Dem(MapScope),
    /// Bake low-poly building meshes (`WMB2`) and their textures.
    Buildings(MapScope),
    /// Merge the `3d` tiles into one mesh per 4x4 ADT chunk and list them in `3d/index.json`.
    BuildingsChunks(BuildingsChunksArgs),
    /// Write foliage species metadata, `WTI1` instance tiles, near meshes and the impostor atlas.
    Foliage(FoliageScope),
    /// Build world-scale `foliage/lod0.bin` (`FLT0`) from existing `WTI1` v1 tiles.
    FoliageLod0(FoliageLod0Args),
    /// Losslessly Zstd-compress the foliage KTX2 pages into `foliage/pages-z`.
    FoliageRepack(RepackScope),
    /// Decode `QuestieDB` NPCs into Postgres.
    Npcs(NpcsArgs),
    /// Export every NPC with its details, positions and raw 3D assets to `NPCS3D_DIR`.
    Npcs3d(Npcs3dArgs),
    /// Run the collision extraction checks of one map and write `collision-check.json`.
    CollisionCheck(CollisionCheckArgs),
    /// Build the route data files (area grids, transport snapshot, route index) from the client tables and the
    /// curated transport file.
    RouteData(RouteDataArgs),
    /// Load a verified `route/v1/` generation and M1 innkeepers into Postgres.
    RouteDataDb(RouteDataDbArgs),
    /// Bake navmesh tiles (C2) and walkability overlays (C3) of one map or every map.
    Navmesh(NavmeshArgs),
    /// Check live navmesh tiles against probes and the overlay (read-only).
    NavmeshCheck(NavmeshCheckArgs),
}

/// Flags of `maelstrom`.
#[derive(Debug, Args)]
pub struct MaelstromArgs {
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Flags of `navmesh-check`.
#[derive(Debug, Args)]
pub struct NavmeshCheckArgs {
    /// Local probes file (8.6).
    #[arg(long, value_name = "FILE")]
    pub probes: PathBuf,
    /// Overlay samples per run (0 = skip).
    #[arg(long, default_value_t = 0)]
    pub overlay_sample: u32,
}

/// Flags of `navmesh`.
#[derive(Debug, Args)]
pub struct NavmeshArgs {
    /// Map selection (`--map-id ID` or `--all`) and the shared flags; `--no-db` is accepted and ignored.
    #[command(flatten)]
    pub scope: MapScope,
    /// Bake only these ADTs (`AX_AY`, two digits each); others keep their index entries.
    #[arg(long, value_delimiter = ',', value_name = "AX_AY,...")]
    pub adts: Vec<String>,
    /// Ignore stored input hashes and bake every selected ADT.
    #[arg(long)]
    pub force: bool,
    /// Sub-tiles per ADT side for this run (4 or 8; part of the settings hash).
    #[arg(long, default_value_t = 4, value_name = "K")]
    pub subtiles_per_adt: u8,
    /// Bake threads; default from `NAV_BAKE_THREADS`, then the memory formula.
    #[arg(long, value_name = "N")]
    pub threads: Option<usize>,
    /// Print what would bake and why; write nothing; take no lock.
    #[arg(long)]
    pub dry_run: bool,
    /// Remove a stale `nav/v1/{mapId}/.lock` before starting.
    #[arg(long)]
    pub break_lock: bool,
    /// Print the input manifest of one ADT and its diff against the last bake; bake nothing.
    #[arg(long, value_name = "AX_AY")]
    pub explain: Option<String>,
    /// Write per-sub-tile OBJ files of input and output into DIR (game-derived: a `.me/` path).
    #[arg(long, value_name = "DIR")]
    pub debug_dump: Option<PathBuf>,
}

/// Flags of `route-data`.
#[derive(Debug, Args)]
pub struct RouteDataArgs {
    /// Remove a stale `route/v1/.lock` left by a crashed run before starting.
    #[arg(long)]
    pub break_lock: bool,
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Flags of `collision-check`.
#[derive(Debug, Args)]
pub struct CollisionCheckArgs {
    /// Map id to check.
    #[arg(long = "map-id", value_name = "ID")]
    pub map_id: u32,
    /// ADT tiles to gather, as `AX_AY` tokens separated by commas (default: every ADT of the map).
    #[arg(long, value_name = "AX_AY,...")]
    pub tiles: Option<String>,
    /// CSV of ground points with the header `id,x,y,z`, in frame F on the map.
    #[arg(long = "ground-points", value_name = "CSV")]
    pub ground_points: Option<PathBuf>,
    /// Also write `collision-<unique_id>.obj` with the collision triangles of this placement.
    #[arg(long = "export-obj", value_name = "UNIQUE_ID")]
    pub export_obj: Option<u32>,
    /// Folder that receives `collision-check.json`; it is created when missing.
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Map selection and shared flags of the map-scoped subcommands.
#[derive(Debug, Args)]
pub struct MapScope {
    /// Map id, for example 0 (Eastern Kingdoms), 1 (Kalimdor) or 2991 (Isla Zephras).
    #[arg(
        long = "map-id",
        visible_alias = "map",
        value_name = "ID",
        conflicts_with = "all"
    )]
    pub map_id: Option<u32>,
    /// Import every known map.
    #[arg(long, conflicts_with = "map_id")]
    pub all: bool,
    /// Write files only; do not update the `maps` rows.
    #[arg(long)]
    pub no_db: bool,
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Map selection plus the foliage flags.
#[derive(Debug, Args)]
pub struct FoliageScope {
    /// The map selection and the shared flags.
    #[command(flatten)]
    pub scope: MapScope,
    /// Maximum number of bakeable species, for spikes and tests.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Octahedral views per side.
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(2..))]
    pub views: u8,
    /// Atlas tile size in pixels.
    #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u32).range(1..))]
    pub tile_size: u32,
    /// Maximum layers per atlas page (default: one species per page, views squared).
    #[arg(long)]
    pub max_layers: Option<u32>,
    /// Bake the KTX2 page atlases (headless wgpu).
    #[arg(long)]
    pub atlas: bool,
    /// Do not bake the KTX2 pages; kept for compatibility with the Python command line.
    #[arg(long = "no-atlas")]
    pub no_atlas: bool,
    /// Export near 3D meshes (`foliage/species/{index}.wmesh` and `.webp`).
    #[arg(long)]
    pub meshes: bool,
    /// Export only near meshes onto an existing atlas bake (implies `--meshes --no-atlas`).
    #[arg(long)]
    pub meshes_only: bool,
    /// Skip the raw RGBA8 `.bin` fallback pages.
    #[arg(long)]
    pub no_atlas_bin: bool,
    /// Ignored: the Rust baker always uses the headless wgpu device.
    #[arg(long, hide = true)]
    pub atlas_backend: Option<String>,
    /// Worker threads for parallel foliage operations (default: CPU count, capped).
    #[arg(long, value_parser = parse_positive_usize)]
    pub workers: Option<usize>,
}

/// Parses a strictly positive integer into `usize`.
///
/// # Arguments
///
/// * `text` - Raw command-line token.
///
/// # Returns
///
/// The parsed value (`>= 1`).
///
/// # Errors
///
/// Returns an error string when `text` is not an integer `>= 1`.
pub(crate) fn parse_positive_usize(text: &str) -> Result<usize, String> {
    let value: usize = text
        .parse()
        .map_err(|_| format!("must be a positive integer, got {text:?}"))?;
    if value == 0 {
        return Err(format!("must be a positive integer, got {text:?}"));
    }
    Ok(value)
}

/// Flags of the `foliage-repack` subcommand.
#[derive(Debug, Args)]
pub struct RepackScope {
    /// Layers per new page, a multiple of layers per species (default: one species per page).
    #[arg(long)]
    pub layers_per_page: Option<u32>,
    /// Zstandard compression level, 1 to 22.
    #[arg(long, default_value_t = DEFAULT_ZSTD_LEVEL)]
    pub zstd_level: i32,
    /// Repack only these old page indices, for example `0,1`.
    #[arg(long)]
    pub pages: Option<String>,
    /// Foliage directory to write to instead of `TILES_DIR/foliage`.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Compress and report the sizes without writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}
