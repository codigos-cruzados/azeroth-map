//! The publish half of a run: the entries and links of the new index, the islands file, the write rule (data files,
//! rotate, nav index, walk index) and the collection of the files no index names.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use bakers::world::world_cell;
use navmesh::index::{
    AdtEntry, AdtFailure, AdtStatus, BakedAdt, CellStatus, IndexLink, IslandsRef, NavIndex,
    WalkCell, WalkFile, WalkIndex, WhpaRef,
};
use navmesh::{
    AdtBytes, AdtKey, AreaLookup, BorderPortals, CrossAdtLink, Generation, IslandTable, NavError,
    TILE_YD, WhpaAdt, WhpaEdge, WhpaGraph, WhpaPortal, WorldPoint, append_cross_adt_links,
    build_adt_edges, extract_border_portals, hex16, label_islands, sha256, south_east,
};
use rayon::prelude::*;
use wowread::world_frame::AdtCoord;

use super::job::{BakedOutput, WalkCellFile};
use super::plan::{files_present, key_of};
use super::verify::CurrentAdt;
use super::{MapContext, MapLink, write_new};
use crate::error::CliError;
use crate::fs_io::write_atomic;

/// Name of the nav index.
pub(crate) const INDEX_NAME: &str = "index.json";

/// Name of the previous nav index.
pub(crate) const INDEX_PREV_NAME: &str = "index.prev.json";

/// What one ADT ended with in this run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AdtResult {
    /// The ADT was planned and its inputs are unchanged: the previous entry stays.
    Skipped,
    /// The ADT was not selected: the previous entry stays, or the ADT is pending.
    NotSelected,
    /// The ADT was baked and verified.
    Baked {
        /// The input hash of the bake.
        hash: [u8; 16],
        /// The file it wrote.
        output: BakedOutput,
    },
    /// The ADT has no polygon.
    Empty {
        /// The input hash of the bake.
        hash: [u8; 16],
    },
    /// The bake or the verify pass failed.
    Failed(AdtFailure),
}

/// The text of the `bakeTraceId` member: the trace id when it is 32 lowercase hexadecimal characters, else zeros.
///
/// # Arguments
///
/// * `trace_id` - The trace id of the run, or `unknown`.
///
/// # Returns
///
/// 32 lowercase hexadecimal characters.
pub(crate) fn index_trace_id(trace_id: &str) -> String {
    let is_hex = trace_id.len() == 32
        && trace_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if is_hex {
        trace_id.to_owned()
    } else {
        "0".repeat(32)
    }
}

/// The index entry a previous run left for an ADT, kept as it is when its files still exist.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `previous` - The previous index.
/// * `previous_walk` - The previous walk index.
/// * `coord` - The ADT.
/// * `check_files` - Whether to demote the entry to pending when a file it names is missing; a failed entry names no
///   file and is always kept.
///
/// # Returns
///
/// The entry, a pending entry when there is none, or a pending entry when a file is missing.
fn kept_entry(
    ctx: &MapContext<'_>,
    previous: Option<&NavIndex>,
    previous_walk: Option<&WalkIndex>,
    coord: AdtCoord,
    check_files: bool,
) -> AdtEntry {
    let pending = AdtEntry {
        ax: coord.x,
        ay: coord.y,
        input_hash: None,
        status: AdtStatus::Pending,
    };
    let Some(entry) = previous.and_then(|index| {
        index
            .adts
            .iter()
            .find(|entry| entry.ax == coord.x && entry.ay == coord.y)
    }) else {
        return pending;
    };
    let keeps_failure = matches!(entry.status, AdtStatus::Failed(_));
    let usable = !check_files
        || keeps_failure
        || files_present(
            &ctx.nav_dir,
            &ctx.walk_dir,
            entry,
            previous_walk,
            ctx.placement.is_some(),
        );
    if usable { entry.clone() } else { pending }
}

/// Builds the entry of every ADT of the map for the new index.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `previous` - The previous index.
/// * `previous_walk` - The previous walk index.
/// * `results` - What each planned ADT ended with; an ADT with no result counts as not selected.
///
/// # Returns
///
/// One entry per ADT of the WDT, sorted by `(ay, ax)`, with the `links` of each baked entry still empty.
pub(crate) fn build_entries(
    ctx: &MapContext<'_>,
    previous: Option<&NavIndex>,
    previous_walk: Option<&WalkIndex>,
    results: &BTreeMap<AdtKey, AdtResult>,
) -> Vec<AdtEntry> {
    let mut coords = ctx.wdt_adts.clone();
    coords.sort_by_key(|coord| (coord.y, coord.x));
    coords.dedup();
    let mut entries = Vec::with_capacity(coords.len());
    for coord in coords {
        let result = results
            .get(&key_of(coord))
            .unwrap_or(&AdtResult::NotSelected);
        let entry = match result {
            AdtResult::Skipped => kept_entry(ctx, previous, previous_walk, coord, false),
            AdtResult::NotSelected => kept_entry(ctx, previous, previous_walk, coord, true),
            AdtResult::Baked { hash, output } => AdtEntry {
                ax: coord.x,
                ay: coord.y,
                input_hash: Some(*hash),
                status: AdtStatus::Baked(BakedAdt {
                    file: output.file.clone(),
                    bytes: output.bytes,
                    sha256: output.sha256,
                    polys: output.polys,
                    subtiles: output.subtiles.clone(),
                    links: Vec::new(),
                }),
            },
            AdtResult::Empty { hash } => AdtEntry {
                ax: coord.x,
                ay: coord.y,
                input_hash: Some(*hash),
                status: AdtStatus::Empty,
            },
            AdtResult::Failed(failure) => AdtEntry {
                ax: coord.x,
                ay: coord.y,
                input_hash: None,
                status: AdtStatus::Failed(failure.clone()),
            },
        };
        entries.push(entry);
    }
    entries
}

/// The ADT that holds a point.
///
/// # Arguments
///
/// * `point` - The point in frame F.
///
/// # Returns
///
/// The key, or `None` outside the grid.
fn adt_of(point: WorldPoint) -> Option<AdtKey> {
    AdtKey::containing(f64::from(point.x), f64::from(point.y)).ok()
}

/// Builds the `links` of the index and fills the `links` of each baked entry.
///
/// A link is in the index when the ADT that holds its end `a` is baked.
///
/// # Arguments
///
/// * `links` - The curated links of the map.
/// * `entries` - The entries of the new index; the `links` of each baked entry are rewritten.
///
/// # Returns
///
/// The index links sorted by id.
pub(crate) fn build_links(links: &[MapLink], entries: &mut [AdtEntry]) -> Vec<IndexLink> {
    let baked: BTreeSet<AdtKey> = entries
        .iter()
        .filter(|entry| matches!(entry.status, AdtStatus::Baked(_)))
        .map(|entry| AdtKey {
            ax: entry.ax,
            ay: entry.ay,
        })
        .collect();
    let mut sorted: Vec<&MapLink> = links.iter().collect();
    sorted.sort_by_key(|link| link.link.link_id);
    let mut out = Vec::new();
    for link in sorted {
        let holder = adt_of(link.link.a);
        if !holder.is_some_and(|key| baked.contains(&key)) {
            continue;
        }
        let mut adts: Vec<AdtKey> = [adt_of(link.link.a), adt_of(link.link.b)]
            .into_iter()
            .flatten()
            .collect();
        adts.sort_by_key(|key| (key.ay, key.ax));
        adts.dedup();
        let length = {
            let (a, b) = (link.link.a, link.link.b);
            let (dx, dy, dz) = (b.x - a.x, b.y - a.y, b.z - a.z);
            (dx * dx + dy * dy + dz * dz).sqrt()
        };
        out.push(IndexLink {
            link_id: link.link.link_id,
            geometry_hash: link.geometry_hash.clone(),
            a: link.link.a,
            b: link.link.b,
            radius_yd: link.link.radius_yd,
            bidirectional: link.link.bidirectional,
            length_yd: length,
            adts,
        });
    }
    for entry in entries.iter_mut() {
        let key = AdtKey {
            ax: entry.ax,
            ay: entry.ay,
        };
        if let AdtStatus::Baked(baked_adt) = &mut entry.status {
            baked_adt.links = out
                .iter()
                .filter(|link| link.adts.contains(&key))
                .map(|link| link.link_id)
                .collect();
        }
    }
    out
}

/// The baked ADTs of a set of entries, as the verify pass and the islands pass read them.
///
/// # Arguments
///
/// * `entries` - The entries.
///
/// # Returns
///
/// The baked ADTs by key.
pub(crate) fn current_of(entries: &[AdtEntry]) -> BTreeMap<AdtKey, CurrentAdt> {
    entries
        .iter()
        .filter_map(|entry| match &entry.status {
            AdtStatus::Baked(baked) => Some((
                AdtKey {
                    ax: entry.ax,
                    ay: entry.ay,
                },
                CurrentAdt {
                    file: baked.file.clone(),
                    sha256: baked.sha256,
                    subtiles: baked.subtiles.clone(),
                },
            )),
            _ => None,
        })
        .collect()
}

/// Reads the staged `WNAV` files for the islands pass.
struct StagedFiles<'a> {
    /// The map folder.
    nav_dir: &'a Path,
    /// The file name of each baked ADT.
    files: BTreeMap<AdtKey, &'a str>,
}

impl AdtBytes for StagedFiles<'_> {
    /// Reads the file of an ADT.
    ///
    /// # Arguments
    ///
    /// * `adt` - The ADT.
    ///
    /// # Returns
    ///
    /// The bytes.
    ///
    /// # Errors
    ///
    /// Returns `NavError::NotKnown` for an ADT that is not baked and `NavError::InvalidArgument` when the file cannot
    /// be read.
    fn read(&self, adt: AdtKey) -> Result<Vec<u8>, NavError> {
        let name = self.files.get(&adt).ok_or(NavError::NotKnown(adt))?;
        fs::read(self.nav_dir.join(name))
            .map_err(|_| NavError::InvalidArgument("a staged WNAV file could not be read"))
    }
}

/// The islands file of a new index.
#[derive(Debug, Clone)]
pub(crate) struct IslandsOutput {
    /// What the index names.
    pub reference: IslandsRef,
    /// The encoded file.
    pub bytes: Vec<u8>,
    /// The in-memory table, reused by the `WHPA` pass without re-decoding.
    pub table: IslandTable,
}

/// The `WHPA` v1 file of a new index.
#[derive(Debug, Clone)]
pub(crate) struct WhpaOutput {
    /// What the index names.
    pub reference: WhpaRef,
    /// The encoded file.
    pub bytes: Vec<u8>,
}

/// Chunk area lookup for one ADT backed by its 256 `MCNK` terrain chunk area ids.
struct AdtAreaLookup {
    adt: AdtKey,
    chunks: [u32; 256],
}

impl AdtAreaLookup {
    /// Loads the 256 chunk area ids of `adt` from `ctx.inputs`, returning all zeros when absent or unreadable.
    fn load(ctx: &MapContext<'_>, adt: AdtKey) -> Self {
        let mut chunks = [0u32; 256];
        let coord = AdtCoord {
            x: adt.ax,
            y: adt.ay,
        };
        if let Ok(Some(collision)) = ctx.inputs.adt(ctx.map_id, coord) {
            for chunk in &collision.terrain.chunks {
                if chunk.index_x < 16 && chunk.index_y < 16 {
                    let idx = usize::from(chunk.index_y) * 16 + usize::from(chunk.index_x);
                    chunks[idx] = chunk.area_id;
                }
            }
        }
        Self { adt, chunks }
    }
}

impl AreaLookup for AdtAreaLookup {
    fn area_at(&self, x: f32, y: f32) -> Option<u32> {
        let chunk_yd = TILE_YD / 16.0;
        let (south, east) = south_east(self.adt, f64::from(x), f64::from(y));
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=15 chunk coordinates"
        )]
        let iy = (south / chunk_yd).floor().clamp(0.0, 15.0) as usize;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=15 chunk coordinates"
        )]
        let ix = (east / chunk_yd).floor().clamp(0.0, 15.0) as usize;
        let area_id = self.chunks[iy * 16 + ix];
        (area_id != 0 && area_id != u32::MAX).then_some(area_id)
    }
}

/// Multi-ADT chunk area lookup for cross-ADT links.
struct MultiAdtAreaLookup {
    by_adt: BTreeMap<AdtKey, AdtAreaLookup>,
}

impl AreaLookup for MultiAdtAreaLookup {
    fn area_at(&self, x: f32, y: f32) -> Option<u32> {
        let adt = AdtKey::containing(f64::from(x), f64::from(y)).ok()?;
        self.by_adt.get(&adt)?.area_at(x, y)
    }
}

/// Reads a staged `WNAV` file and verifies its SHA-256 against `entry`.
fn read_verified_wnav(
    nav_dir: &Path,
    adt: AdtKey,
    entry: &CurrentAdt,
) -> Result<Vec<u8>, CliError> {
    let path = nav_dir.join(&entry.file);
    let bytes = fs::read(&path).map_err(|source| CliError::Io {
        path: path.display().to_string(),
        source,
    })?;
    if sha256(&bytes) != entry.sha256 {
        return Err(CliError::Navmesh(format!(
            "staged WNAV of ADT {:02}_{:02} failed SHA-256 check during WHPA bake",
            adt.ax, adt.ay
        )));
    }
    Ok(bytes)
}

/// One per-ADT parallel job for `WHPA` intra-cluster edge building.
type EdgeJob<'a> = (AdtKey, &'a CurrentAdt, &'a [(u32, WorldPoint, u32)]);

/// Builds the `WHPA` v1 hierarchical graph for a map in parallel via `rayon` and encodes it.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `current` - The baked ADTs of the new index.
/// * `links` - The curated links of the new index.
/// * `islands` - The labelled islands table of the new index.
///
/// # Returns
///
/// The encoded `WHPA` file and its index reference.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] or [`CliError::Io`] when reading staged tiles or baking the graph fails.
#[allow(
    clippy::too_many_lines,
    reason = "cohesive two-phase parallel WHPA v1 builder over border portals, cross-ADT links and per-ADT edges"
)]
pub(crate) fn build_whpa_file(
    ctx: &MapContext<'_>,
    current: &BTreeMap<AdtKey, CurrentAdt>,
    links: &[IndexLink],
    islands: &IslandTable,
) -> Result<WhpaOutput, CliError> {
    let mut ordered: Vec<(AdtKey, &CurrentAdt)> =
        current.iter().map(|(key, entry)| (*key, entry)).collect();
    ordered.sort_by_key(|(adt, _)| (adt.ay, adt.ax));

    let mut pairs: Vec<(AdtKey, AdtKey)> = Vec::new();
    for &(adt, _) in &ordered {
        for next in [
            (adt.ax < 63).then_some(AdtKey {
                ax: adt.ax + 1,
                ay: adt.ay,
            }),
            (adt.ay < 63).then_some(AdtKey {
                ax: adt.ax,
                ay: adt.ay + 1,
            }),
        ]
        .into_iter()
        .flatten()
        {
            if current.contains_key(&next) {
                pairs.push((adt, next));
            }
        }
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(ctx.threads.max(1))
        .thread_name(|index| format!("navmesh-whpa-{index}"))
        .build()
        .map_err(|error| CliError::Navmesh(format!("WHPA thread pool failed: {error}")))?;

    let border_results: Vec<Result<BorderPortals, CliError>> = pool.install(|| {
        pairs
            .par_iter()
            .map(|&(adt_a, adt_b)| {
                let raw_a = read_verified_wnav(&ctx.nav_dir, adt_a, &current[&adt_a])?;
                let raw_b = read_verified_wnav(&ctx.nav_dir, adt_b, &current[&adt_b])?;
                extract_border_portals(ctx.map_id, &ctx.nav, islands, adt_a, &raw_a, adt_b, &raw_b)
                    .map_err(|error| {
                        CliError::Navmesh(format!("WHPA portal extraction failed: {error}"))
                    })
            })
            .collect()
    });

    let mut portals: Vec<WhpaPortal> = Vec::new();
    let mut edges: Vec<WhpaEdge> = Vec::new();
    for result in border_results {
        let bp = result?;
        for ep in bp.portals {
            portals.push(WhpaPortal {
                adt_a: bp.adt_a,
                adt_b: bp.adt_b,
                pos: ep.pos,
                width_yd: ep.width_yd,
                island: ep.island,
                area: ep.area,
            });
        }
    }

    let cross_links: Vec<CrossAdtLink> = links
        .iter()
        .filter_map(|link| {
            let adt_a = adt_of(link.a)?;
            let adt_b = adt_of(link.b)?;
            if adt_a != adt_b && current.contains_key(&adt_a) && current.contains_key(&adt_b) {
                Some(CrossAdtLink {
                    link_id: link.link_id,
                    adt_a,
                    a: link.a,
                    adt_b,
                    b: link.b,
                    bidirectional: link.bidirectional,
                })
            } else {
                None
            }
        })
        .collect();
    if !cross_links.is_empty() {
        let mut cross_wnavs = BTreeMap::new();
        let mut area_map = BTreeMap::new();
        for link in &cross_links {
            for adt in [link.adt_a, link.adt_b] {
                if let std::collections::btree_map::Entry::Vacant(slot) = cross_wnavs.entry(adt) {
                    slot.insert(read_verified_wnav(&ctx.nav_dir, adt, &current[&adt])?);
                    area_map.insert(adt, AdtAreaLookup::load(ctx, adt));
                }
            }
        }
        let lookup = MultiAdtAreaLookup { by_adt: area_map };
        append_cross_adt_links(
            ctx.map_id,
            &ctx.nav,
            islands,
            &cross_links,
            &cross_wnavs,
            &lookup,
            &mut portals,
            &mut edges,
        )
        .map_err(|error| CliError::Navmesh(format!("WHPA cross-ADT link failed: {error}")))?;
    }

    let mut portals_by_adt: BTreeMap<AdtKey, Vec<(u32, WorldPoint, u32)>> = BTreeMap::new();
    for (idx, portal) in portals.iter().enumerate() {
        let pid = u32::try_from(idx)
            .map_err(|_| CliError::Navmesh("WHPA portal count overflow".to_owned()))?;
        portals_by_adt
            .entry(portal.adt_a)
            .or_default()
            .push((pid, portal.pos, portal.island));
        if portal.adt_b != portal.adt_a {
            portals_by_adt
                .entry(portal.adt_b)
                .or_default()
                .push((pid, portal.pos, portal.island));
        }
    }

    let mut links_by_adt: BTreeMap<AdtKey, Vec<u32>> = BTreeMap::new();
    for link in links {
        for &adt in &link.adts {
            links_by_adt.entry(adt).or_default().push(link.link_id);
        }
    }

    let edge_jobs: Vec<EdgeJob<'_>> = ordered
        .iter()
        .filter_map(|&(adt, entry)| {
            let list = portals_by_adt.get(&adt)?;
            (list.len() >= 2).then_some((adt, entry, list.as_slice()))
        })
        .collect();

    let edge_results: Vec<Result<Vec<WhpaEdge>, CliError>> = pool.install(|| {
        edge_jobs
            .par_iter()
            .map(|&(adt, entry, adt_portals)| {
                let raw = read_verified_wnav(&ctx.nav_dir, adt, entry)?;
                let area_lookup = AdtAreaLookup::load(ctx, adt);
                let local_links = links_by_adt.get(&adt).map_or(&[][..], Vec::as_slice);
                build_adt_edges(
                    ctx.map_id,
                    &ctx.nav,
                    adt,
                    &raw,
                    local_links,
                    adt_portals,
                    &area_lookup,
                )
                .map_err(|error| {
                    CliError::Navmesh(format!(
                        "WHPA edge bake of ADT {:02}_{:02} failed: {error}",
                        adt.ax, adt.ay
                    ))
                })
            })
            .collect()
    });
    for result in edge_results {
        edges.extend(result?);
    }

    let whpa_adts: Vec<WhpaAdt> = ordered
        .iter()
        .map(|&(adt, entry)| WhpaAdt {
            adt,
            sha256: entry.sha256,
        })
        .collect();
    let graph = WhpaGraph::from_parts(
        ctx.map_id,
        ctx.nav.settings_hash(),
        whpa_adts,
        portals,
        edges,
    )
    .map_err(|error| CliError::Navmesh(format!("WHPA graph assembly failed: {error}")))?;
    let bytes = graph.encode();
    let sha = sha256(&bytes);
    let reference = WhpaRef {
        file: format!("hpa-{}.whpa", hex16(&sha)),
        bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        sha256: sha,
        portals: u32::try_from(graph.portal_count()).unwrap_or(u32::MAX),
        edges: u32::try_from(graph.edge_count()).unwrap_or(u32::MAX),
    };
    Ok(WhpaOutput { reference, bytes })
}

/// Labels the islands of the baked ADTs of the new index and encodes the `WISL` file.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `current` - The baked ADTs of the new index.
///
/// # Returns
///
/// The file and the reference the index holds.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] when the labelling fails.
pub(crate) fn label(
    ctx: &MapContext<'_>,
    current: &BTreeMap<AdtKey, CurrentAdt>,
) -> Result<IslandsOutput, CliError> {
    let adts: Vec<(AdtKey, [u8; 32])> = current
        .iter()
        .map(|(key, entry)| (*key, entry.sha256))
        .collect();
    let staged = StagedFiles {
        nav_dir: &ctx.nav_dir,
        files: current
            .iter()
            .map(|(key, entry)| (*key, entry.file.as_str()))
            .collect(),
    };
    let table = label_islands(ctx.map_id, &ctx.nav, &adts, &staged)
        .map_err(|error| CliError::Navmesh(format!("island labelling failed: {error}")))?;
    let bytes = table.encode(ctx.map_id, ctx.nav.settings_hash());
    let sha = sha256(&bytes);
    let reference = IslandsRef {
        file: format!("islands-{}.wisl", hex16(&sha)),
        bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        sha256: sha,
        count: table.count(),
    };
    Ok(IslandsOutput {
        reference,
        bytes,
        table,
    })
}

/// Assembles the new nav index; its generation is computed from its content.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `entries` - The entries, with their links filled.
/// * `links` - The index links.
/// * `islands` - The islands reference.
/// * `whpa` - The optional `WHPA` v1 hierarchical graph reference.
///
/// # Returns
///
/// The index.
pub(crate) fn build_nav_index(
    ctx: &MapContext<'_>,
    entries: Vec<AdtEntry>,
    links: Vec<IndexLink>,
    islands: IslandsRef,
    whpa: Option<WhpaRef>,
) -> NavIndex {
    let mut range: Option<(f32, f32)> = None;
    for entry in &entries {
        if let AdtStatus::Baked(baked) = &entry.status {
            for subtile in &baked.subtiles {
                range = Some(match range {
                    Some((low, high)) => (low.min(subtile.z_min), high.max(subtile.z_max)),
                    None => (subtile.z_min, subtile.z_max),
                });
            }
        }
    }
    let (z_min, z_max) = range.unwrap_or((0.0, 0.0));
    let mut index = NavIndex {
        map_id: ctx.map_id,
        generation: Generation(0),
        settings_hash: ctx.nav.settings_hash(),
        settings: ctx.nav,
        z_min,
        z_max,
        islands,
        whpa,
        adts: entries,
        links,
        bake_trace_id: index_trace_id(&ctx.trace_id),
    };
    index.generation = index.compute_generation();
    index
}

/// Builds the walk index of the new generation.
///
/// # Arguments
///
/// * `ctx` - The run context; its placement must exist.
/// * `index` - The new nav index.
/// * `previous_walk` - The previous walk index, whose files serve the ADTs that were not baked in this run.
/// * `fresh` - The walk files written in this run, by ADT.
///
/// # Returns
///
/// The index with its cells sorted by `(wy, wx)`; an ADT whose world cell cannot be resolved has no cell.
pub(crate) fn build_walk_index(
    ctx: &MapContext<'_>,
    index: &NavIndex,
    previous_walk: Option<&WalkIndex>,
    fresh: &BTreeMap<AdtKey, WalkCellFile>,
) -> Option<WalkIndex> {
    let placement = ctx.placement.as_ref()?;
    let mut cells = Vec::with_capacity(index.adts.len());
    for entry in &index.adts {
        let key = AdtKey {
            ax: entry.ax,
            ay: entry.ay,
        };
        let status = match &entry.status {
            AdtStatus::Baked(_) => CellStatus::Baked,
            AdtStatus::Empty => CellStatus::Empty,
            AdtStatus::Failed(_) => CellStatus::Failed,
            AdtStatus::Pending => CellStatus::Pending,
        };
        let cell = world_cell(placement, i32::from(entry.ax), i32::from(entry.ay)).ok();
        let Some((wx, wy)) =
            cell.and_then(|(x, y)| Some((u16::try_from(x).ok()?, u16::try_from(y).ok()?)))
        else {
            continue;
        };
        let file: Option<WalkFile> = match status {
            CellStatus::Baked | CellStatus::Empty => fresh
                .get(&key)
                .map(|written| written.file.clone())
                .or_else(|| {
                    previous_walk.and_then(|walk| {
                        walk.cells
                            .iter()
                            .find(|old| old.ax == entry.ax && old.ay == entry.ay)
                            .and_then(|old| old.file.clone())
                    })
                }),
            CellStatus::Failed | CellStatus::Pending => None,
        };
        cells.push(WalkCell {
            wx,
            wy,
            ax: entry.ax,
            ay: entry.ay,
            status,
            file,
        });
    }
    cells.sort_by_key(|cell| (cell.wy, cell.wx));
    Some(WalkIndex {
        map_id: ctx.map_id,
        nav_generation: index.generation,
        settings_hash: index.settings_hash,
        cells,
    })
}

/// Reads a file that may not exist.
///
/// # Arguments
///
/// * `path` - The file.
///
/// # Returns
///
/// The bytes, or `None` when the file does not exist.
///
/// # Errors
///
/// Returns [`CliError::Io`] for any other read error.
pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, CliError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CliError::Io {
            path: path.display().to_string(),
            source,
        }),
    }
}

/// Writes the islands file when its name does not exist yet.
///
/// # Arguments
///
/// * `nav_dir` - The map folder.
/// * `islands` - The file.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the write fails.
pub(crate) fn write_islands(nav_dir: &Path, islands: &IslandsOutput) -> Result<(), CliError> {
    write_new(&nav_dir.join(&islands.reference.file), &islands.bytes)
}

/// Writes the `WHPA` v1 file when its name does not exist yet.
///
/// # Arguments
///
/// * `nav_dir` - The map folder.
/// * `whpa` - The file.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the write fails.
pub(crate) fn write_whpa(nav_dir: &Path, whpa: &WhpaOutput) -> Result<(), CliError> {
    write_new(&nav_dir.join(&whpa.reference.file), &whpa.bytes)
}

/// Rotates and writes the nav index: the current `index.json` becomes `index.prev.json`, then the new index is
/// written.
///
/// # Arguments
///
/// * `nav_dir` - The map folder.
/// * `previous_bytes` - The bytes of the current `index.json`, `None` for a first run.
/// * `new_bytes` - The bytes of the new index.
///
/// # Errors
///
/// Returns [`CliError::Io`] when a write fails.
pub(crate) fn write_nav_index(
    nav_dir: &Path,
    previous_bytes: Option<&[u8]>,
    new_bytes: &[u8],
) -> Result<(), CliError> {
    if let Some(bytes) = previous_bytes {
        write_atomic(&nav_dir.join(INDEX_PREV_NAME), bytes)?;
    }
    write_atomic(&nav_dir.join(INDEX_NAME), new_bytes)
}

/// The file names a nav index names, relative to the map folder.
///
/// # Arguments
///
/// * `index` - The index.
///
/// # Returns
///
/// The `t/...wnav` names and the islands name.
fn named_files(index: &NavIndex) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    names.insert(index.islands.file.clone());
    if let Some(whpa) = &index.whpa {
        names.insert(whpa.file.clone());
    }
    for entry in &index.adts {
        if let AdtStatus::Baked(baked) = &entry.status {
            names.insert(baked.file.clone());
        }
    }
    names
}

/// Whether a file name has an extension.
///
/// # Arguments
///
/// * `name` - The file name.
/// * `extension` - The extension without the dot.
///
/// # Returns
///
/// True when the extension matches, ignoring case.
fn has_extension(name: &str, extension: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// Removes the files in a folder that match a predicate.
///
/// # Arguments
///
/// * `dir` - The folder; a missing folder removes nothing.
/// * `should_remove` - Decides from the file name.
///
/// # Returns
///
/// The number of files removed.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the folder cannot be listed or a file cannot be removed.
fn remove_matching(dir: &Path, should_remove: &dyn Fn(&str) -> bool) -> Result<u32, CliError> {
    let io = |path: &Path, source: std::io::Error| CliError::Io {
        path: path.display().to_string(),
        source,
    };
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(io(dir, source)),
    };
    let mut removed = 0u32;
    for item in listing {
        let item = item.map_err(|source| io(dir, source))?;
        let is_file = item.file_type().is_ok_and(|kind| kind.is_file());
        let name = item.file_name().to_string_lossy().into_owned();
        if is_file && should_remove(&name) {
            fs::remove_file(item.path()).map_err(|source| io(&item.path(), source))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Collects the files no index names: unnamed `WNAV` and `WISL` files, unnamed `WWLK` files and stale `.part` files.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `index` - The new nav index.
/// * `walk` - The new walk index, when the map has a walk overlay.
///
/// # Returns
///
/// The number of files removed. Files named by the new index or by `index.prev.json` are kept, and so is everything
/// that is not a data file (the indexes, `report.json`, `inputs/`, the lock).
///
/// # Errors
///
/// Returns [`CliError::Io`] when a folder cannot be listed or a file cannot be removed.
pub(crate) fn collect(
    ctx: &MapContext<'_>,
    index: &NavIndex,
    walk: Option<&WalkIndex>,
) -> Result<u32, CliError> {
    let mut named = named_files(index);
    let prev_bytes = read_optional(&ctx.nav_dir.join(INDEX_PREV_NAME))?;
    if let Some(prev) = prev_bytes.and_then(|bytes| NavIndex::parse(&bytes).ok()) {
        named.extend(named_files(&prev));
    }
    let mut removed = 0;
    removed += remove_matching(&ctx.nav_dir.join("t"), &|name| {
        let is_data = has_extension(name, "wnav");
        let is_part = has_extension(name, "part");
        is_part || (is_data && !named.contains(&format!("t/{name}")))
    })?;
    removed += remove_matching(&ctx.nav_dir, &|name| {
        let is_islands = name.starts_with("islands-") && has_extension(name, "wisl");
        let is_whpa = name.starts_with("hpa-") && has_extension(name, "whpa");
        let is_part = has_extension(name, "part");
        is_part || ((is_islands || is_whpa) && !named.contains(name))
    })?;
    removed += remove_matching(&ctx.nav_dir.join("inputs"), &|name| {
        has_extension(name, "part")
    })?;
    if let Some(walk) = walk {
        let walk_named: BTreeSet<&str> = walk
            .cells
            .iter()
            .filter_map(|cell| cell.file.as_ref().map(|file| file.name.as_str()))
            .collect();
        removed += remove_matching(&ctx.walk_dir, &|name| {
            let is_data = has_extension(name, "wwlk");
            let is_part = has_extension(name, "part");
            is_part || (is_data && !walk_named.contains(name))
        })?;
    }
    Ok(removed)
}
