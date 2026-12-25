//! The bake report `nav/v1/{mapId}/report.json` and the process memory sampler.
//!
//! The report holds game-derived numbers and stays local. It is built from plain values, so its shape is testable
//! without a bake.

use std::fs;

use bakers::collision::TileCollisionStats;
use navmesh::index::AdtFailure;
use navmesh::{ADT_BAKE_MAX_MS, AREAS, WNAV_MAX_BYTES, WNAV_P95_BYTES, WWLK_P95_BYTES, hex};
use serde_json::{Map, Value};

use super::plan::{ManifestDiff, canonical_bytes};
use crate::collision_inputs::CacheStats;

/// Version of the report format.
const REPORT_VERSION: u64 = 1;

/// How many entries each list of extremes holds.
const TOP_COUNT: usize = 20;

/// Share of the polygon cap from which a sub-tile is near the cap.
const NEAR_CAP_RATIO: f32 = 0.9;

/// Share of the height grid from which a sub-tile is near the vertical limit.
const NEAR_SPAN_RATIO: f64 = 0.9;

/// Cells of the library height grid.
const HEIGHT_GRID_CELLS: f64 = 8191.0;

/// Mean, 95th percentile and maximum of the height error of one ADT, in yards.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct HeightBias {
    /// Mean error.
    pub mean: f32,
    /// 95th percentile.
    pub p95: f32,
    /// Largest error.
    pub max: f32,
}

/// One steep triangle and the area the bake gave it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SteepSample {
    /// Slope of the input triangle in degrees.
    pub slope_deg: f32,
    /// The area id found within the climb, `None` when no polygon was found.
    pub area: Option<u8>,
}

/// The numbers of one baked sub-tile.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubtileReport {
    /// Column inside the ADT.
    pub sc: u8,
    /// Row inside the ADT.
    pub sr: u8,
    /// Polygons.
    pub polys: u32,
    /// Vertices.
    pub verts: u32,
    /// Detail triangles.
    pub detail_tris: u32,
    /// Polygons per area id; index 0 is unused.
    pub polys_by_area: [u32; 9],
    /// Polygon count over the polygon cap.
    pub cap_ratio: f32,
    /// Lowest height.
    pub z_min: f32,
    /// Highest height.
    pub z_max: f32,
    /// Bytes of the Detour tile.
    pub bytes: u64,
    /// Bake time in milliseconds.
    pub bake_ms: u32,
    /// Border edge pairs matched by the verify pass.
    pub border_edges: u32,
    /// Matched pairs without a link, from the verify pass.
    pub border_unlinked: u32,
    /// Contours the library triangulated in part.
    pub partial_contours: u32,
}

/// One off-mesh link baked into an ADT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkReport {
    /// The link id.
    pub link_id: u32,
    /// Column of the sub-tile that holds the link.
    pub sc: u8,
    /// Row of the sub-tile that holds the link.
    pub sr: u8,
    /// Whether each end is attached, filled by the verify pass.
    pub attached: Option<[bool; 2]>,
}

/// The numbers one job collects for one ADT.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct AdtReport {
    /// Milliseconds spent in the gather.
    pub gather_ms: u64,
    /// Milliseconds spent in the bake.
    pub bake_ms: u64,
    /// Heap bytes of the gather.
    pub tile_collision_bytes: u64,
    /// The counters of the gather.
    pub c1: Option<TileCollisionStats>,
    /// Degenerate triangles dropped.
    pub degenerate_dropped: u64,
    /// Bytes of the `WNAV` file.
    pub bytes: u64,
    /// Bytes of the `WWLK` file.
    pub walk_bytes: u64,
    /// The height error of the navmesh surface.
    pub height_bias: Option<HeightBias>,
    /// The steep samples.
    pub steep_samples: Vec<SteepSample>,
    /// Surface vertices that kept the detail height.
    pub surface_vertices_unsnapped: u32,
    /// Surface triangles with no source under them.
    pub surface_source_misses: u32,
    /// Water triangles that lie under the terrain.
    pub water_under_terrain: u32,
    /// Polygons per area id; index 0 is unused.
    pub polys_by_area: [u32; 9],
    /// The baked sub-tiles.
    pub subtiles: Vec<SubtileReport>,
    /// The links baked into the ADT.
    pub links: Vec<LinkReport>,
}

/// One ADT of the report.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AdtRow {
    /// Column.
    pub ax: u8,
    /// Row.
    pub ay: u8,
    /// `baked`, `skipped`, `empty`, `failed` or `pending`.
    pub status: &'static str,
    /// The input hash of this run, when the ADT was planned.
    pub input_hash: Option<[u8; 16]>,
    /// What changed against the previous manifest, `None` when there was none.
    pub changed_inputs: Option<ManifestDiff>,
    /// The failure.
    pub error: Option<AdtFailure>,
    /// The numbers of the job; default for an ADT that did not run.
    pub report: AdtReport,
}

/// The islands pass of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct IslandsReport {
    /// Number of islands.
    pub count: u32,
    /// Milliseconds of the labelling.
    pub ms: u64,
    /// Estimated peak bytes of the labelling.
    pub peak_bytes: u64,
    /// Bytes of the `WISL` file.
    pub wisl_bytes: u64,
}

/// The `WHPA` v1 hierarchical graph pass of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct WhpaReport {
    /// Number of portal nodes.
    pub portals: u32,
    /// Number of hierarchical edges.
    pub edges: u32,
    /// Milliseconds of the `WHPA` build.
    pub ms: u64,
    /// Bytes of the `WHPA` file.
    pub whpa_bytes: u64,
}

/// The run-level values of the report.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunInfo {
    /// Trace id of the run.
    pub trace_id: String,
    /// Generation of the published index.
    pub generation: String,
    /// Start of the run, RFC 3339.
    pub started_at: String,
    /// Wall time of the run in milliseconds.
    pub wall_ms: u64,
    /// Bake threads.
    pub threads: usize,
    /// Memory budget in MiB.
    pub memory_budget_mib: u64,
    /// Peak resident bytes, `None` where the process status is unreadable.
    pub peak_rss_bytes: Option<u64>,
    /// Hash of the bake settings.
    pub settings_hash: u64,
    /// The settings fields that differ from the previous index.
    pub settings_changed: Vec<&'static str>,
    /// Whether `--force` was given.
    pub force: bool,
    /// The `--adts` selection as `AX_AY` texts.
    pub adts: Vec<String>,
    /// Sub-tiles per ADT edge.
    pub subtiles_per_adt: u8,
    /// Listing misses of the placement index.
    pub listing_misses: u32,
    /// Counters of the collision caches.
    pub cache: CacheStats,
    /// The islands pass.
    pub islands: IslandsReport,
    /// The `WHPA` v1 pass.
    pub whpa: WhpaReport,
    /// Cell height in yards, for the vertical span estimate.
    pub cell_height_yd: f32,
    /// Climb plus agent height in yards, for the vertical span estimate.
    pub column_margin_yd: f32,
}

/// A JSON object whose keys are inserted in ascending order.
///
/// # Arguments
///
/// * `pairs` - The members.
///
/// # Returns
///
/// The object.
fn object(mut pairs: Vec<(&str, Value)>) -> Value {
    pairs.sort_by(|left, right| left.0.cmp(right.0));
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert(key.to_owned(), value);
    }
    Value::Object(map)
}

/// A JSON number from an `f32`; a non-finite value becomes `null`.
///
/// # Arguments
///
/// * `value` - The number.
///
/// # Returns
///
/// The JSON number.
fn float(value: f32) -> Value {
    serde_json::Number::from_f64(f64::from(value)).map_or(Value::Null, Value::Number)
}

/// Sum, 95th percentile and maximum of a list of sizes.
///
/// # Arguments
///
/// * `values` - The sizes, in any order.
///
/// # Returns
///
/// `{ sum, p95, max }` with zeros for an empty list.
fn size_stats(values: &[u64]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let sum: u64 = sorted.iter().sum();
    let p95 = if sorted.is_empty() {
        0
    } else {
        sorted[(sorted.len() * 95).div_ceil(100).max(1) - 1]
    };
    let max = sorted.last().copied().unwrap_or(0);
    object(vec![
        ("sum", Value::from(sum)),
        ("p95", Value::from(p95)),
        ("max", Value::from(max)),
    ])
}

/// The 95th percentile of a list of sizes by the nearest-rank rule.
///
/// # Arguments
///
/// * `values` - The sizes.
///
/// # Returns
///
/// The percentile, 0 for an empty list.
fn p95_of(values: &[u64]) -> u64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    if sorted.is_empty() {
        0
    } else {
        sorted[(sorted.len() * 95).div_ceil(100).max(1) - 1]
    }
}

/// The counters of the gather as a JSON object (counts only).
///
/// # Arguments
///
/// * `stats` - The counters.
///
/// # Returns
///
/// The object.
fn c1_json(stats: &TileCollisionStats) -> Value {
    object(vec![
        ("terrainTriangles", Value::from(stats.terrain_triangles)),
        (
            "impassableTriangles",
            Value::from(stats.impassable_triangles),
        ),
        ("holeCells", Value::from(stats.hole_cells)),
        ("wmoPlacements", Value::from(stats.wmo_placements)),
        ("wmoGroups", Value::from(stats.wmo_groups)),
        ("wmoGroupsSkipped", Value::from(stats.wmo_groups_skipped)),
        ("wmoFaces", Value::from(stats.wmo_faces)),
        ("doodads", Value::from(stats.doodads)),
        ("m2Placements", Value::from(stats.m2_placements)),
        ("m2Triangles", Value::from(stats.m2_triangles)),
        ("m2Flipped", Value::from(stats.m2_flipped)),
        ("liquidCells", Value::from(stats.liquid_cells)),
        ("hazardCells", Value::from(stats.hazard_cells)),
        (
            "liquidCellsOverHoles",
            Value::from(stats.liquid_cells_over_holes),
        ),
        (
            "liquidFloorGroupFaces",
            Value::from(stats.liquid_floor_group_faces),
        ),
        (
            "liquidFloorPlacementFaces",
            Value::from(stats.liquid_floor_placement_faces),
        ),
        (
            "liquidFloorTerrain",
            Value::from(stats.liquid_floor_terrain),
        ),
        (
            "liquidFloorFallbacks",
            Value::from(stats.liquid_floor_fallbacks),
        ),
        (
            "liquidFallbackFaceAboveSurface",
            Value::from(stats.liquid_fallback_face_above_surface),
        ),
        (
            "liquidFallbackNoFace",
            Value::from(stats.liquid_fallback_no_face),
        ),
        (
            "unresolvedWmoLiquids",
            Value::from(stats.unresolved_wmo_liquids),
        ),
        ("wholeGroupLiquids", Value::from(stats.whole_group_liquids)),
        ("modfZeroScale", Value::from(stats.modf_zero_scale)),
        ("doodadSetsClipped", Value::from(stats.doodad_sets_clipped)),
        (
            "doodadTransformFallbacks",
            Value::from(stats.doodad_transform_fallbacks),
        ),
        (
            "wmoLiquidNonFiniteHeights",
            Value::from(stats.wmo_liquid_non_finite_heights),
        ),
        (
            "skippedModels",
            Value::from(u64::try_from(stats.skipped_models.len()).unwrap_or(u64::MAX)),
        ),
    ])
}

/// The counters of the collision caches as a JSON object.
///
/// # Arguments
///
/// * `cache` - The counters.
///
/// # Returns
///
/// The object.
fn cache_json(cache: &CacheStats) -> Value {
    object(vec![
        ("adtHits", Value::from(cache.adt_hits)),
        ("adtMisses", Value::from(cache.adt_misses)),
        ("modelHits", Value::from(cache.model_hits)),
        ("modelMisses", Value::from(cache.model_misses)),
        ("modelEvictions", Value::from(cache.model_evictions)),
        (
            "modelResidentBytes",
            Value::from(cache.model_resident_bytes),
        ),
    ])
}

/// One sub-tile as a JSON object.
///
/// # Arguments
///
/// * `subtile` - The numbers of the sub-tile.
///
/// # Returns
///
/// The object.
fn subtile_json(subtile: &SubtileReport) -> Value {
    object(vec![
        ("sc", Value::from(subtile.sc)),
        ("sr", Value::from(subtile.sr)),
        ("polys", Value::from(subtile.polys)),
        ("verts", Value::from(subtile.verts)),
        ("detailTris", Value::from(subtile.detail_tris)),
        (
            "polysByArea",
            Value::Array(
                subtile
                    .polys_by_area
                    .iter()
                    .map(|n| Value::from(*n))
                    .collect(),
            ),
        ),
        ("capRatio", float(subtile.cap_ratio)),
        ("zMin", float(subtile.z_min)),
        ("zMax", float(subtile.z_max)),
        ("bytes", Value::from(subtile.bytes)),
        ("bakeMs", Value::from(subtile.bake_ms)),
        ("borderEdges", Value::from(subtile.border_edges)),
        ("borderUnlinked", Value::from(subtile.border_unlinked)),
        ("partialContours", Value::from(subtile.partial_contours)),
    ])
}

/// The manifest diff as a JSON object.
///
/// # Arguments
///
/// * `diff` - The counts.
///
/// # Returns
///
/// The object.
fn diff_json(diff: &ManifestDiff) -> Value {
    object(vec![
        ("filesAdded", Value::from(diff.files_added)),
        ("filesRemoved", Value::from(diff.files_removed)),
        ("filesChanged", Value::from(diff.files_changed)),
        ("linksAdded", Value::from(diff.links_added)),
        ("linksRemoved", Value::from(diff.links_removed)),
        ("linksChanged", Value::from(diff.links_changed)),
    ])
}

/// One ADT as a JSON object.
///
/// # Arguments
///
/// * `row` - The ADT.
///
/// # Returns
///
/// The object with the members of the per-ADT block of the report.
fn adt_json(row: &AdtRow) -> Value {
    let report = &row.report;
    let height_bias = report.height_bias.as_ref().map_or(Value::Null, |bias| {
        object(vec![
            ("mean", float(bias.mean)),
            ("p95", float(bias.p95)),
            ("max", float(bias.max)),
        ])
    });
    let steep: Vec<Value> = report
        .steep_samples
        .iter()
        .map(|sample| {
            object(vec![
                ("slopeDeg", float(sample.slope_deg)),
                ("area", sample.area.map_or(Value::Null, Value::from)),
            ])
        })
        .collect();
    let error = row.error.as_ref().map_or(Value::Null, |failure| {
        object(vec![
            ("kind", Value::from(failure.kind.as_str())),
            ("sc", failure.sc.map_or(Value::Null, Value::from)),
            ("sr", failure.sr.map_or(Value::Null, Value::from)),
            ("detail", Value::from(failure.detail.as_str())),
        ])
    });
    object(vec![
        ("ax", Value::from(row.ax)),
        ("ay", Value::from(row.ay)),
        ("status", Value::from(row.status)),
        (
            "inputHash",
            row.input_hash
                .map_or(Value::Null, |hash| Value::from(hex(&hash))),
        ),
        (
            "changedInputs",
            row.changed_inputs.as_ref().map_or(Value::Null, diff_json),
        ),
        ("bakeMs", Value::from(report.bake_ms)),
        ("gatherMs", Value::from(report.gather_ms)),
        (
            "tileCollisionBytes",
            Value::from(report.tile_collision_bytes),
        ),
        ("c1", report.c1.as_ref().map_or(Value::Null, c1_json)),
        ("degenerateDropped", Value::from(report.degenerate_dropped)),
        ("bytes", Value::from(report.bytes)),
        ("walkBytes", Value::from(report.walk_bytes)),
        ("heightBias", height_bias),
        ("steepSamples", Value::Array(steep)),
        (
            "surfaceVerticesUnsnapped",
            Value::from(report.surface_vertices_unsnapped),
        ),
        (
            "surfaceSourceMisses",
            Value::from(report.surface_source_misses),
        ),
        ("waterUnderTerrain", Value::from(report.water_under_terrain)),
        (
            "subtiles",
            Value::Array(report.subtiles.iter().map(subtile_json).collect()),
        ),
        ("error", error),
    ])
}

/// How much of the height grid a sub-tile column needs.
///
/// # Arguments
///
/// * `subtile` - The sub-tile.
/// * `info` - The run values with the cell height and the column margin.
///
/// # Returns
///
/// The share of the allowed cells, an estimate from the polygon height range plus the climb and the agent height.
fn span_ratio(subtile: &SubtileReport, info: &RunInfo) -> f64 {
    let span = f64::from(subtile.z_max - subtile.z_min) + f64::from(info.column_margin_yd);
    span / (f64::from(info.cell_height_yd) * HEIGHT_GRID_CELLS)
}

/// One entry of a list of extremes.
///
/// # Arguments
///
/// * `row` - The ADT.
/// * `subtile` - The sub-tile, when the value belongs to one.
/// * `value` - The value.
///
/// # Returns
///
/// The object.
fn extreme(row: &AdtRow, subtile: Option<&SubtileReport>, value: Value) -> Value {
    let mut pairs = vec![
        ("ax", Value::from(row.ax)),
        ("ay", Value::from(row.ay)),
        ("value", value),
    ];
    if let Some(subtile) = subtile {
        pairs.push(("sc", Value::from(subtile.sc)));
        pairs.push(("sr", Value::from(subtile.sr)));
    }
    object(pairs)
}

/// The top entries of a list by a number.
///
/// # Arguments
///
/// * `entries` - `(sort key, entry)` pairs.
///
/// # Returns
///
/// The [`TOP_COUNT`] entries with the largest keys, largest first.
fn top(mut entries: Vec<(f64, Value)>) -> Value {
    entries.sort_by(|left, right| right.0.total_cmp(&left.0));
    Value::Array(
        entries
            .into_iter()
            .take(TOP_COUNT)
            .map(|(_, entry)| entry)
            .collect(),
    )
}

/// The lists of the extremes of the run.
///
/// # Arguments
///
/// * `rows` - The ADTs.
/// * `info` - The run values.
///
/// # Returns
///
/// The object with the top 20 sub-tiles by cap ratio, bake time, bytes and vertical span, and the top 20 ADTs by the
/// 95th percentile of the height error.
fn extremes_json(rows: &[AdtRow], info: &RunInfo) -> Value {
    let mut cap = Vec::new();
    let mut time = Vec::new();
    let mut bytes = Vec::new();
    let mut span = Vec::new();
    let mut bias = Vec::new();
    for row in rows {
        for subtile in &row.report.subtiles {
            cap.push((
                f64::from(subtile.cap_ratio),
                extreme(row, Some(subtile), float(subtile.cap_ratio)),
            ));
            time.push((
                f64::from(subtile.bake_ms),
                extreme(row, Some(subtile), Value::from(subtile.bake_ms)),
            ));
            bytes.push((
                f64::from(u32::try_from(subtile.bytes).unwrap_or(u32::MAX)),
                extreme(row, Some(subtile), Value::from(subtile.bytes)),
            ));
            let ratio = span_ratio(subtile, info);
            span.push((ratio, extreme(row, Some(subtile), Value::from(ratio))));
        }
        if let Some(found) = &row.report.height_bias {
            bias.push((f64::from(found.p95), extreme(row, None, float(found.p95))));
        }
    }
    object(vec![
        ("capRatio", top(cap)),
        ("bakeMs", top(time)),
        ("bytes", top(bytes)),
        ("verticalSpan", top(span)),
        ("heightBiasP95", top(bias)),
    ])
}

/// One warning entry.
///
/// # Arguments
///
/// * `kind` - The warning name.
/// * `row` - The ADT it concerns, `None` for a map-wide warning.
/// * `subtile` - The sub-tile, when the warning names one.
/// * `value` - The measured value.
/// * `limit` - The limit it passed.
///
/// # Returns
///
/// The object.
fn warning(
    kind: &str,
    row: Option<&AdtRow>,
    subtile: Option<&SubtileReport>,
    value: Value,
    limit: Value,
) -> Value {
    let mut pairs = vec![
        ("kind", Value::from(kind)),
        ("value", value),
        ("limit", limit),
    ];
    if let Some(row) = row {
        pairs.push(("ax", Value::from(row.ax)));
        pairs.push(("ay", Value::from(row.ay)));
    }
    if let Some(subtile) = subtile {
        pairs.push(("sc", Value::from(subtile.sc)));
        pairs.push(("sr", Value::from(subtile.sr)));
    }
    object(pairs)
}

/// The size, time and cap warnings of the run.
///
/// # Arguments
///
/// * `rows` - The ADTs.
/// * `info` - The run values.
///
/// # Returns
///
/// The warnings: `adt_bytes_over_budget` (a `WNAV` above the maximum, or the 95th percentile above its budget),
/// `walk_bytes_over_budget` (the 95th percentile of the `WWLK` files above its budget), `subtile_near_cap`,
/// `vertical_span_near_limit` and `bake_time_over_budget`.
fn warnings_json(rows: &[AdtRow], info: &RunInfo) -> Value {
    let mut out = Vec::new();
    let wnav: Vec<u64> = rows
        .iter()
        .filter(|row| row.report.bytes > 0)
        .map(|row| row.report.bytes)
        .collect();
    let walk: Vec<u64> = rows
        .iter()
        .filter(|row| row.report.walk_bytes > 0)
        .map(|row| row.report.walk_bytes)
        .collect();
    for row in rows {
        if row.report.bytes > WNAV_MAX_BYTES {
            out.push(warning(
                "adt_bytes_over_budget",
                Some(row),
                None,
                Value::from(row.report.bytes),
                Value::from(WNAV_MAX_BYTES),
            ));
        }
        if row.report.bake_ms > ADT_BAKE_MAX_MS {
            out.push(warning(
                "bake_time_over_budget",
                Some(row),
                None,
                Value::from(row.report.bake_ms),
                Value::from(ADT_BAKE_MAX_MS),
            ));
        }
        for subtile in &row.report.subtiles {
            if subtile.cap_ratio > NEAR_CAP_RATIO {
                out.push(warning(
                    "subtile_near_cap",
                    Some(row),
                    Some(subtile),
                    float(subtile.cap_ratio),
                    float(NEAR_CAP_RATIO),
                ));
            }
            let ratio = span_ratio(subtile, info);
            if ratio > NEAR_SPAN_RATIO {
                out.push(warning(
                    "vertical_span_near_limit",
                    Some(row),
                    Some(subtile),
                    Value::from(ratio),
                    Value::from(NEAR_SPAN_RATIO),
                ));
            }
        }
    }
    let wnav_p95 = p95_of(&wnav);
    if wnav_p95 > WNAV_P95_BYTES {
        out.push(warning(
            "adt_bytes_over_budget",
            None,
            None,
            Value::from(wnav_p95),
            Value::from(WNAV_P95_BYTES),
        ));
    }
    let walk_p95 = p95_of(&walk);
    if walk_p95 > WWLK_P95_BYTES {
        out.push(warning(
            "walk_bytes_over_budget",
            None,
            None,
            Value::from(walk_p95),
            Value::from(WWLK_P95_BYTES),
        ));
    }
    Value::Array(out)
}

/// The per-area polygon totals as an object from the area name to the count.
///
/// # Arguments
///
/// * `rows` - The ADTs.
///
/// # Returns
///
/// The object, with every area of the table present.
fn polys_by_area_json(rows: &[AdtRow]) -> Value {
    let mut totals = [0u64; 9];
    for row in rows {
        for (slot, count) in totals.iter_mut().zip(row.report.polys_by_area) {
            *slot += u64::from(count);
        }
    }
    let pairs: Vec<(&str, Value)> = AREAS
        .iter()
        .map(|area| (area.name, Value::from(totals[usize::from(area.area as u8)])))
        .collect();
    object(pairs)
}

/// The links of the run: the sub-tile each one was baked into and whether each end is attached.
///
/// # Arguments
///
/// * `rows` - The ADTs.
///
/// # Returns
///
/// One object per link, sorted by id.
fn links_json(rows: &[AdtRow]) -> Value {
    let mut links: Vec<(u32, Value)> = Vec::new();
    for row in rows {
        for link in &row.report.links {
            let attached = link.attached.map_or(Value::Null, |ends| {
                Value::Array(vec![Value::from(ends[0]), Value::from(ends[1])])
            });
            links.push((
                link.link_id,
                object(vec![
                    ("linkId", Value::from(link.link_id)),
                    ("ax", Value::from(row.ax)),
                    ("ay", Value::from(row.ay)),
                    ("sc", Value::from(link.sc)),
                    ("sr", Value::from(link.sr)),
                    ("attached", attached),
                ]),
            ));
        }
    }
    links.sort_by_key(|(id, _)| *id);
    Value::Array(links.into_iter().map(|(_, value)| value).collect())
}

/// Builds the report.
///
/// # Arguments
///
/// * `info` - The run-level values.
/// * `rows` - Every ADT of the map, ascending by `(ay, ax)`.
///
/// # Returns
///
/// The canonical JSON bytes of the report.
#[allow(
    clippy::too_many_lines,
    reason = "single top-level report document builder assembling run, totals, ADTs, links, extremes and warnings"
)]
pub(crate) fn report_json(info: &RunInfo, rows: &[AdtRow]) -> Vec<u8> {
    let count = |status: &str| {
        u64::try_from(rows.iter().filter(|row| row.status == status).count()).unwrap_or(u64::MAX)
    };
    let sizes = |pick: fn(&AdtReport) -> u64| -> Vec<u64> {
        rows.iter()
            .map(|row| pick(&row.report))
            .filter(|bytes| *bytes > 0)
            .collect()
    };
    let sum = |pick: fn(&AdtReport) -> u32| -> u64 {
        rows.iter().map(|row| u64::from(pick(&row.report))).sum()
    };
    let flags = object(vec![
        ("force", Value::from(info.force)),
        (
            "adts",
            Value::Array(
                info.adts
                    .iter()
                    .map(|text| Value::from(text.as_str()))
                    .collect(),
            ),
        ),
        ("subtilesPerAdt", Value::from(info.subtiles_per_adt)),
    ]);
    let run = object(vec![
        ("traceId", Value::from(info.trace_id.as_str())),
        ("generation", Value::from(info.generation.as_str())),
        ("startedAt", Value::from(info.started_at.as_str())),
        ("wallMs", Value::from(info.wall_ms)),
        (
            "threads",
            Value::from(u64::try_from(info.threads).unwrap_or(u64::MAX)),
        ),
        ("memoryBudgetMiB", Value::from(info.memory_budget_mib)),
        (
            "peakRssBytes",
            info.peak_rss_bytes.map_or(Value::Null, Value::from),
        ),
        (
            "settingsHash",
            Value::from(format!("{:016x}", info.settings_hash)),
        ),
        (
            "settingsChanged",
            Value::Array(
                info.settings_changed
                    .iter()
                    .map(|name| Value::from(*name))
                    .collect(),
            ),
        ),
        ("flags", flags),
        ("listingMisses", Value::from(info.listing_misses)),
        ("cache", cache_json(&info.cache)),
    ]);
    let totals = object(vec![
        (
            "adts",
            object(vec![
                ("baked", Value::from(count("baked"))),
                ("skipped", Value::from(count("skipped"))),
                ("empty", Value::from(count("empty"))),
                ("failed", Value::from(count("failed"))),
                ("pending", Value::from(count("pending"))),
            ]),
        ),
        ("polysByArea", polys_by_area_json(rows)),
        ("wnavBytes", size_stats(&sizes(|report| report.bytes))),
        ("wwlkBytes", size_stats(&sizes(|report| report.walk_bytes))),
        ("wislBytes", Value::from(info.islands.wisl_bytes)),
        ("islands", Value::from(info.islands.count)),
        ("islandsMs", Value::from(info.islands.ms)),
        ("islandsPeakBytes", Value::from(info.islands.peak_bytes)),
        ("whpaBytes", Value::from(info.whpa.whpa_bytes)),
        ("whpaPortals", Value::from(info.whpa.portals)),
        ("whpaEdges", Value::from(info.whpa.edges)),
        ("whpaMs", Value::from(info.whpa.ms)),
        (
            "surfaceVerticesUnsnapped",
            Value::from(sum(|report| report.surface_vertices_unsnapped)),
        ),
        (
            "surfaceSourceMisses",
            Value::from(sum(|report| report.surface_source_misses)),
        ),
        (
            "waterUnderTerrain",
            Value::from(sum(|report| report.water_under_terrain)),
        ),
    ]);
    let document = object(vec![
        ("version", Value::from(REPORT_VERSION)),
        ("run", run),
        ("totals", totals),
        ("adts", Value::Array(rows.iter().map(adt_json).collect())),
        ("links", links_json(rows)),
        ("extremes", extremes_json(rows, info)),
        ("warnings", warnings_json(rows, info)),
    ]);
    canonical_bytes(&document)
}

/// Reads the peak resident set of the process from the text of `/proc/self/status`.
///
/// # Arguments
///
/// * `status` - The text of the status file.
///
/// # Returns
///
/// The `VmHWM` value in bytes, or `None` when the line is missing or malformed.
pub(crate) fn parse_vm_hwm(status: &str) -> Option<u64> {
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let mut parts = line.split_whitespace().skip(1);
    let kib: u64 = parts.next()?.parse().ok()?;
    if parts.next() != Some("kB") {
        return None;
    }
    kib.checked_mul(1024)
}

/// Reads the peak resident set of this process.
///
/// # Returns
///
/// The `VmHWM` of `/proc/self/status` in bytes, or `None` where the file cannot be read.
pub(crate) fn peak_rss_bytes() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    parse_vm_hwm(&status)
}
