//! The `buildings-chunks` stage: merge the `3d` tiles into one `WMB2` v3 mesh per 4x4 ADT chunk.
//!
//! The `buildings` stage writes one tile per world ADT and lists them in `3d/index.json`. Between the silhouette and the
//! per-ADT detail tiers the engine draws one mesh per 4x4 chunk, so this stage reads every tile the index lists, merges the
//! batches of the 16 (or fewer) tiles that share a chunk, writes `chunk_{cx}_{cy}.wmb` and replaces `index.json["chunks"]`.
//! The rest of the index, `tiles` included, is kept as it was.
//!
//! The merge is idempotent: it only depends on the tiles the index lists, so it can run after any combination of map runs.
//! A listed tile that cannot be read or decoded fails the run instead of producing a chunk with a hole.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bakers::buildings::BUILDINGS_INDEX_VERSION;
use bakers::buildings::chunks::{chunk_key, merge_wmb_tiles};
use bakers::buildings::wmb::decode_wmb_v3;
use clap::Args;
use rayon::prelude::*;
use serde_json::{Map, Value};

use crate::error::CliError;
use crate::fs_io::write_atomic;
use crate::settings::Settings;

/// Flags of the `buildings-chunks` subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct BuildingsChunksArgs {
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// One entry of `3d/index.json` `chunks`, for a chunk written in this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildingsChunkEntry {
    /// Chunk column (`wx / 4`).
    pub cx: i32,
    /// Chunk row (`wy / 4`).
    pub cy: i32,
    /// Smallest world ADT column of the chunk.
    pub wx_min: i32,
    /// Smallest world ADT row of the chunk.
    pub wy_min: i32,
    /// Largest world ADT column of the chunk.
    pub wx_max: i32,
    /// Largest world ADT row of the chunk.
    pub wy_max: i32,
    /// Relative file name of the chunk.
    pub file: String,
    /// Triangles stored in the chunk.
    pub triangles: u64,
    /// Size of the chunk file in bytes.
    pub bytes: u64,
}

impl BuildingsChunkEntry {
    /// Serializes the entry in the compact shape the engine reads.
    ///
    /// # Returns
    ///
    /// The entry as a JSON object.
    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("cx".to_owned(), Value::from(self.cx));
        object.insert("cy".to_owned(), Value::from(self.cy));
        object.insert("wxMin".to_owned(), Value::from(self.wx_min));
        object.insert("wyMin".to_owned(), Value::from(self.wy_min));
        object.insert("wxMax".to_owned(), Value::from(self.wx_max));
        object.insert("wyMax".to_owned(), Value::from(self.wy_max));
        object.insert("file".to_owned(), Value::from(self.file.clone()));
        object.insert("triangles".to_owned(), Value::from(self.triangles));
        object.insert("bytes".to_owned(), Value::from(self.bytes));
        Value::Object(object)
    }
}

/// Counters of one `buildings-chunks` run, logged in `buildings_chunks.summary`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BuildingsChunksStats {
    /// Tiles of the index that carry usable coordinates.
    pub tiles: usize,
    /// Chunks written.
    pub chunks: usize,
    /// Triangles across every chunk written.
    pub triangles: u64,
    /// Sum of the chunk file sizes written.
    pub bytes: u64,
}

/// One tile of the index, as far as the chunk grouping needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TileRef {
    /// World ADT column.
    wx: i32,
    /// World ADT row.
    wy: i32,
    /// Relative file name of the tile.
    file: String,
}

/// One encoded chunk, ready to be written.
struct EncodedChunk {
    /// The index entry of the chunk.
    entry: BuildingsChunkEntry,
    /// The chunk bytes.
    payload: Vec<u8>,
}

/// Runs the `buildings-chunks` stage over every tile `TILES_DIR/3d/index.json` lists.
///
/// # Arguments
///
/// * `settings` - Environment settings; `tiles_dir` holds `3d/index.json` and receives the chunks.
///
/// # Returns
///
/// The counters of the run.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the index is missing or malformed, when a listed tile cannot be read or is not a v3
/// tile, or when no chunk could be produced; [`CliError::Io`] for a failed write; and [`CliError::Encode`] when the tiles of
/// one chunk cannot be merged.
pub fn run_buildings_chunks(settings: &Settings) -> Result<BuildingsChunksStats, CliError> {
    let out_dir = settings.tiles_dir.join("3d");
    let index_path = out_dir.join("index.json");
    if !index_path.is_file() {
        return Err(CliError::Import(format!(
            "no buildings index at {}; run the buildings stage first",
            index_path.display()
        )));
    }
    let text = fs::read_to_string(&index_path).map_err(|source| io_error(&index_path, source))?;
    let root = parse_index(&text, &index_path)?;
    let groups = group_tiles(&root, &index_path)?;
    let encoded = encode_chunks(&out_dir, &groups)?;
    if !groups.is_empty() && encoded.is_empty() {
        return Err(CliError::Import(format!(
            "none of the {} tile(s) listed by {} could be decoded as a v3 tile; reimport them with this binary",
            groups.values().map(Vec::len).sum::<usize>(),
            index_path.display()
        )));
    }
    let (mut stats, entries) = write_chunks(&out_dir, encoded)?;
    stats.tiles = groups.values().map(Vec::len).sum();
    write_index(&index_path, root, &entries)?;

    tracing::info!(
        event = "buildings_chunks.summary",
        tiles = stats.tiles,
        chunks = stats.chunks,
        triangles = stats.triangles,
        bytes = stats.bytes,
        output = out_dir.display().to_string(),
    );
    Ok(stats)
}

/// Parses `3d/index.json` into its top-level object.
///
/// # Arguments
///
/// * `text` - The index file content.
/// * `path` - Path of the index, for the error message.
///
/// # Returns
///
/// The index object, with its `tiles` array checked to exist.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the text is not a JSON object with a `tiles` array.
fn parse_index(text: &str, path: &Path) -> Result<Map<String, Value>, CliError> {
    let Value::Object(root) = serde_json::from_str::<Value>(text).map_err(|_| malformed(path))?
    else {
        return Err(malformed(path));
    };
    if !matches!(root.get("tiles"), Some(Value::Array(_))) {
        return Err(malformed(path));
    }
    Ok(root)
}

/// Groups the tiles of the index by 4x4 chunk.
///
/// # Arguments
///
/// * `root` - The parsed index.
/// * `path` - Path of the index, for the error message.
///
/// # Returns
///
/// The tiles of each chunk, keyed by `(cx, cy)` in ascending order.
///
/// # Errors
///
/// Returns [`CliError::Import`] when `tiles` is not an array.
fn group_tiles(
    root: &Map<String, Value>,
    path: &Path,
) -> Result<BTreeMap<(i32, i32), Vec<TileRef>>, CliError> {
    let Some(Value::Array(entries)) = root.get("tiles") else {
        return Err(malformed(path));
    };
    let mut groups: BTreeMap<(i32, i32), Vec<TileRef>> = BTreeMap::new();
    let mut skipped = 0_usize;
    for entry in entries {
        match parse_tile(entry) {
            Some(tile) => groups
                .entry(chunk_key(tile.wx, tile.wy))
                .or_default()
                .push(tile),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(event = "buildings_chunks.tile_skipped", entries = skipped);
    }
    Ok(groups)
}

/// Reads, decodes and merges the tiles of every chunk, in parallel.
///
/// # Arguments
///
/// * `out_dir` - The `3d` folder that holds the tiles.
/// * `groups` - The tiles of each chunk, keyed by `(cx, cy)`.
///
/// # Returns
///
/// One encoded chunk per group that produced geometry, in group order.
///
/// # Errors
///
/// Returns [`CliError::Encode`] when the tiles of one chunk cannot be merged.
fn encode_chunks(
    out_dir: &Path,
    groups: &BTreeMap<(i32, i32), Vec<TileRef>>,
) -> Result<Vec<EncodedChunk>, CliError> {
    let encoded: Vec<Option<EncodedChunk>> = groups
        .par_iter()
        .map(|((cx, cy), tiles)| encode_chunk(out_dir, *cx, *cy, tiles))
        .collect::<Result<Vec<_>, CliError>>()?;
    Ok(encoded.into_iter().flatten().collect())
}

/// Reads, decodes and merges the tiles of one chunk.
///
/// A listed tile that cannot be read or decoded is an error: a chunk with a hole would draw incomplete geometry at mid
/// zoom instead of failing where the operator can see it.
///
/// # Arguments
///
/// * `out_dir` - The `3d` folder that holds the tiles.
/// * `cx` - Chunk column.
/// * `cy` - Chunk row.
/// * `tiles` - The tiles of the chunk, as the index lists them.
///
/// # Returns
///
/// The encoded chunk, or `None` when its tiles carry no triangles.
///
/// # Errors
///
/// Returns [`CliError::Import`] when a listed tile cannot be read or is not a v3 tile, and [`CliError::Encode`] when the
/// tiles cannot be merged into one tile.
fn encode_chunk(
    out_dir: &Path,
    cx: i32,
    cy: i32,
    tiles: &[TileRef],
) -> Result<Option<EncodedChunk>, CliError> {
    let mut decoded = Vec::with_capacity(tiles.len());
    for tile in tiles {
        let path = out_dir.join(&tile.file);
        let bytes = fs::read(&path).map_err(|source| {
            CliError::Import(format!(
                "building tile {} listed by the index is not readable: {source}",
                tile.file
            ))
        })?;
        let batches = decode_wmb_v3(&bytes).map_err(|error| {
            CliError::Import(format!(
                "building tile {} listed by the index cannot be decoded: {error}",
                tile.file
            ))
        })?;
        decoded.push(batches);
    }
    let triangles: usize = decoded.iter().map(|tile| tile.triangle_count()).sum();
    if triangles == 0 {
        return Ok(None);
    }
    let payload = merge_wmb_tiles(&decoded)?;
    let entry = BuildingsChunkEntry {
        cx,
        cy,
        wx_min: tiles.iter().map(|tile| tile.wx).min().unwrap_or(cx),
        wy_min: tiles.iter().map(|tile| tile.wy).min().unwrap_or(cy),
        wx_max: tiles.iter().map(|tile| tile.wx).max().unwrap_or(cx),
        wy_max: tiles.iter().map(|tile| tile.wy).max().unwrap_or(cy),
        file: format!("chunk_{cx}_{cy}.wmb"),
        triangles: triangles as u64,
        bytes: payload.len() as u64,
    };
    tracing::debug!(
        event = "buildings_chunks.chunk",
        cx,
        cy,
        tiles = tiles.len(),
        triangles,
        bytes = payload.len(),
    );
    Ok(Some(EncodedChunk { entry, payload }))
}

/// Writes the encoded chunks and totals their counters.
///
/// # Arguments
///
/// * `out_dir` - The `3d` folder that receives the chunks.
/// * `encoded` - The chunks to write, in index order.
///
/// # Returns
///
/// The counters of the written chunks and their index entries.
///
/// # Errors
///
/// Returns [`CliError::Io`] when a chunk cannot be written.
fn write_chunks(
    out_dir: &Path,
    encoded: Vec<EncodedChunk>,
) -> Result<(BuildingsChunksStats, Vec<BuildingsChunkEntry>), CliError> {
    let mut stats = BuildingsChunksStats::default();
    let mut entries = Vec::with_capacity(encoded.len());
    for chunk in encoded {
        write_atomic(&out_dir.join(&chunk.entry.file), &chunk.payload)?;
        stats.bytes += chunk.entry.bytes;
        stats.triangles += chunk.entry.triangles;
        entries.push(chunk.entry);
    }
    stats.chunks = entries.len();
    Ok((stats, entries))
}

/// Writes the index with the new `chunks` array and the current schema version, keeping every other key.
///
/// # Arguments
///
/// * `index_path` - Path of `index.json`.
/// * `root` - The parsed index the run started from.
/// * `entries` - The chunk entries to publish.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the index cannot be encoded and [`CliError::Io`] when it cannot be written.
fn write_index(
    index_path: &Path,
    mut root: Map<String, Value>,
    entries: &[BuildingsChunkEntry],
) -> Result<(), CliError> {
    root.insert("version".to_owned(), Value::from(BUILDINGS_INDEX_VERSION));
    root.insert(
        "chunks".to_owned(),
        Value::Array(entries.iter().map(BuildingsChunkEntry::to_json).collect()),
    );
    let payload = serde_json::to_vec(&Value::Object(root))
        .map_err(|error| CliError::Import(format!("cannot encode 3d/index.json: {error}")))?;
    write_atomic(index_path, &payload)
}

/// Reads the `(wx, wy, file)` of one `tiles` entry of the index.
///
/// # Arguments
///
/// * `entry` - One element of `index.json["tiles"]`.
///
/// # Returns
///
/// The tile reference, or `None` when the entry lacks an integer coordinate or a file name, or a coordinate does not fit
/// the world grid type.
fn parse_tile(entry: &Value) -> Option<TileRef> {
    let object = entry.as_object()?;
    let wx = integer(object.get("wx")?)?;
    let wy = integer(object.get("wy")?)?;
    let file = object.get("file")?.as_str()?;
    Some(TileRef {
        wx: i32::try_from(wx).ok()?,
        wy: i32::try_from(wy).ok()?,
        file: file.to_owned(),
    })
}

/// Reads a JSON number as an integer, truncating a float toward zero.
///
/// # Arguments
///
/// * `value` - The JSON value.
///
/// # Returns
///
/// The integer, or `None` when the value is not a number.
fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number.trunc() as i64))
}

/// Builds the error of a malformed buildings index.
///
/// # Arguments
///
/// * `path` - Path of the index.
///
/// # Returns
///
/// The error of the run.
fn malformed(path: &Path) -> CliError {
    CliError::Import(format!(
        "malformed buildings index at {}: expected an object with a tiles array",
        path.display()
    ))
}

/// Wraps an I/O error with the path it happened on.
///
/// # Arguments
///
/// * `path` - The path of the failed operation.
/// * `source` - The underlying error.
///
/// # Returns
///
/// The error of the run.
fn io_error(path: &Path, source: io::Error) -> CliError {
    CliError::Io {
        path: path.display().to_string(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bakers::buildings::wmb::encode_wmb_v3;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Creates an empty scratch folder under the system temporary directory.
    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wowmap_chunks_test_{label}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Encodes a one-triangle v3 tile for the given texture.
    fn tile(fdid: u32, x: f32) -> Vec<u8> {
        let positions = vec![[x, 0.5, 5.0], [x + 0.01, 0.5, 5.0], [x, 0.51, 5.0]];
        let uvs = vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        let normals = vec![[0.0, 0.0, 1.0]; 3];
        let colors = vec![[200_u8, 150, 100]; 3];
        encode_wmb_v3(&positions, &uvs, &normals, &colors, &[fdid], true).expect("encode tile")
    }

    /// Writes an index listing the given tiles, plus an unrelated key that must survive.
    fn write_index(out_dir: &Path, tiles: &[(&str, i32, i32)]) {
        let entries: Vec<Value> = tiles
            .iter()
            .map(|(file, wx, wy)| {
                let mut object = Map::new();
                object.insert("wx".to_owned(), Value::from(*wx));
                object.insert("wy".to_owned(), Value::from(*wy));
                object.insert("file".to_owned(), Value::from(*file));
                object.insert("triangles".to_owned(), Value::from(1));
                object.insert("bytes".to_owned(), Value::from(1));
                Value::Object(object)
            })
            .collect();
        let mut root = Map::new();
        root.insert("version".to_owned(), Value::from(2));
        root.insert("tiles".to_owned(), Value::Array(entries));
        root.insert("lod0".to_owned(), Value::Array(Vec::new()));
        let text = serde_json::to_string(&Value::Object(root)).expect("encode index");
        fs::write(out_dir.join("index.json"), text).expect("write index");
    }

    /// The stage groups at four ADTs, merges the tiles and rewrites the chunks and the version only.
    #[test]
    fn run_groups_tiles_merges_them_and_keeps_the_rest_of_the_index() {
        let dir = temp_dir("run");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        fs::write(out_dir.join("0_0.wmb"), tile(7, 0.1)).expect("write tile");
        fs::write(out_dir.join("3_2.wmb"), tile(7, 0.2)).expect("write tile");
        fs::write(out_dir.join("4_4.wmb"), tile(9, 0.3)).expect("write tile");
        write_index(
            &out_dir,
            &[("0_0.wmb", 0, 0), ("3_2.wmb", 3, 2), ("4_4.wmb", 4, 4)],
        );
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let stats = run_buildings_chunks(&settings).expect("run chunks");
        assert_eq!(stats.tiles, 3);
        assert_eq!(stats.chunks, 2);
        assert_eq!(stats.triangles, 3);
        assert!(out_dir.join("chunk_0_0.wmb").is_file());
        assert!(out_dir.join("chunk_1_1.wmb").is_file());
        assert!(!crate::fs_io::part_path(&out_dir.join("chunk_0_0.wmb")).exists());

        let text = fs::read_to_string(out_dir.join("index.json")).expect("read index");
        let index: Value = serde_json::from_str(&text).expect("parse index");
        assert_eq!(index["version"], Value::from(3));
        assert_eq!(index["tiles"].as_array().expect("tiles").len(), 3);
        assert!(index.get("lod0").is_some(), "unrelated keys survive");
        let chunks = index["chunks"].as_array().expect("chunks");
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0]["cx"], Value::from(0));
        assert_eq!(chunks[0]["cy"], Value::from(0));
        assert_eq!(chunks[0]["wxMin"], Value::from(0));
        assert_eq!(chunks[0]["wxMax"], Value::from(3));
        assert_eq!(chunks[0]["wyMin"], Value::from(0));
        assert_eq!(chunks[0]["wyMax"], Value::from(2));
        assert_eq!(chunks[0]["triangles"], Value::from(2));
        assert_eq!(chunks[0]["file"], Value::from("chunk_0_0.wmb"));
        assert_eq!(chunks[1]["cx"], Value::from(1));

        let _ = fs::remove_dir_all(&dir);
    }

    /// The stage refuses to run without a buildings index.
    #[test]
    fn run_without_an_index_is_an_error() {
        let dir = temp_dir("no-index");
        fs::create_dir_all(dir.join("3d")).expect("create 3d");
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let error = run_buildings_chunks(&settings).expect_err("no index");

        assert!(matches!(error, CliError::Import(_)));
        let _ = fs::remove_dir_all(&dir);
    }

    /// An index without a `tiles` array is an error, not an empty chunk list over the live index.
    #[test]
    fn run_rejects_an_index_without_tiles() {
        let dir = temp_dir("no-tiles");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        fs::write(out_dir.join("index.json"), "{\"version\":3}").expect("write index");
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let error = run_buildings_chunks(&settings).expect_err("no tiles array");

        assert!(matches!(error, CliError::Import(_)));
        assert_eq!(
            fs::read_to_string(out_dir.join("index.json")).expect("read index"),
            "{\"version\":3}",
            "the index is left untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Tiles that are listed but none of which decodes is an error, never an empty `chunks` list.
    #[test]
    fn run_fails_when_no_listed_tile_decodes() {
        let dir = temp_dir("v2-tiles");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        // A v2 file: the index lists it, but the chunk stage only reads v3.
        fs::write(
            out_dir.join("0_0.wmb"),
            b"WMB2\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        )
        .expect("write v2 tile");
        write_index(&out_dir, &[("0_0.wmb", 0, 0)]);
        let before = fs::read_to_string(out_dir.join("index.json")).expect("read index");
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let error = run_buildings_chunks(&settings).expect_err("v2 tiles");

        assert!(matches!(error, CliError::Import(_)));
        assert_eq!(
            fs::read_to_string(out_dir.join("index.json")).expect("read index"),
            before,
            "the index of a volume that must be reimported is left untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An index that lists no tiles is not an error: the stage publishes an empty chunk list.
    #[test]
    fn run_with_no_tiles_publishes_an_empty_chunk_list() {
        let dir = temp_dir("no-tile-entries");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        write_index(&out_dir, &[]);
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let stats = run_buildings_chunks(&settings).expect("run chunks");

        assert_eq!(stats.tiles, 0);
        assert_eq!(stats.chunks, 0);
        let index: Value = serde_json::from_str(
            &fs::read_to_string(out_dir.join("index.json")).expect("read index"),
        )
        .expect("parse index");
        assert_eq!(index["version"], Value::from(3));
        assert!(index["chunks"].as_array().expect("chunks").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A listed v3 tile with no triangles leaves nothing to publish: that is an error, not an empty `chunks` list.
    #[test]
    fn run_fails_when_listed_tiles_carry_no_triangles() {
        let dir = temp_dir("empty-tiles");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        let empty = encode_wmb_v3(&[], &[], &[], &[], &[], true).expect("encode empty tile");
        fs::write(out_dir.join("0_0.wmb"), empty).expect("write empty tile");
        write_index(&out_dir, &[("0_0.wmb", 0, 0)]);
        let before = fs::read_to_string(out_dir.join("index.json")).expect("read index");
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let error = run_buildings_chunks(&settings).expect_err("no triangles");

        assert!(matches!(error, CliError::Import(_)));
        assert_eq!(
            fs::read_to_string(out_dir.join("index.json")).expect("read index"),
            before,
            "the index is left untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An entry with a non-numeric coordinate is skipped; the rest of the chunk is still written.
    #[test]
    fn run_skips_a_malformed_index_entry() {
        let dir = temp_dir("malformed");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        fs::write(out_dir.join("0_0.wmb"), tile(7, 0.1)).expect("write tile");
        fs::write(
            out_dir.join("index.json"),
            concat!(
                "{\"version\":3,\"tiles\":[",
                "{\"wx\":0,\"wy\":0,\"file\":\"0_0.wmb\",\"triangles\":1,\"bytes\":1},",
                "{\"wx\":\"oops\",\"wy\":1,\"file\":\"1_1.wmb\",\"triangles\":1,\"bytes\":1}",
                "]}"
            ),
        )
        .expect("write index");
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let stats = run_buildings_chunks(&settings).expect("run chunks");
        assert_eq!(stats.tiles, 1, "the malformed entry is not grouped");
        assert_eq!(stats.chunks, 1);
        let index: Value = serde_json::from_str(
            &fs::read_to_string(out_dir.join("index.json")).expect("read index"),
        )
        .expect("parse index");
        assert_eq!(
            index["chunks"][0]["wxMax"],
            Value::from(0),
            "the chunk covers the readable tile only"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A listed tile that is not on disk fails the run before anything is published.
    #[test]
    fn run_fails_when_a_listed_tile_is_missing() {
        let dir = temp_dir("missing");
        let out_dir = dir.join("3d");
        fs::create_dir_all(&out_dir).expect("create 3d");
        fs::write(out_dir.join("0_0.wmb"), tile(7, 0.1)).expect("write tile");
        write_index(&out_dir, &[("0_0.wmb", 0, 0), ("1_1.wmb", 1, 1)]);
        let before = fs::read_to_string(out_dir.join("index.json")).expect("read index");
        let settings = Settings {
            wow_root: PathBuf::from("unused"),
            wow_product: "wowf".to_owned(),
            tiles_dir: dir.clone(),
            cache_dir: PathBuf::from("unused"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };

        let error = run_buildings_chunks(&settings).expect_err("missing tile");

        assert!(matches!(error, CliError::Import(_)));
        assert_eq!(
            fs::read_to_string(out_dir.join("index.json")).expect("read index"),
            before,
            "the index is left untouched"
        );
        assert!(
            !out_dir.join("chunk_0_0.wmb").exists(),
            "no chunk is written for a group that lost a tile"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
