//! The `npcs-3d` command: a full, offline export of every NPC and its 3D assets to a separate volume.
//!
//! Output layout under `NPCS3D_DIR`:
//! - `npcs/{id}.json`: the QuestieDB details, every spawn position, the derived faction relation and an explicit
//!   `route: null` (the client addons carry no route or waypoint data).
//! - `tables/{name}.db2`: the raw creature tables, copied byte for byte, so no column is lost.
//! - `models/{fdid}/`: the raw `.m2`, its `.skin` files and the textures of every creature model in the listfile.
//! - `index.json`: the counters, the table list and the model list.
//!
//! The install is read-only. A model that cannot be read is logged and skipped; it never aborts the export.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bakers::coords::wow_to_lng_lat;
use bakers::points::{ZoneResolver, load_zone_resolver};
use clap::Args;
use serde_json::{Map, Value};
use wowread::addon_questiedb::NpcRecord;
use wowread::db2_tables::{UiMapAssignmentRow, decode_ui_map_assignments, index_zone_assignments};
use wowread::listfile::Listfile;
use wowread::m2::parse_m2;

use crate::addons::questiedb::{load_npcs_with_spawns, read_text, resolve_addon_path};
use crate::error::CliError;
use crate::fs_io::{LISTFILE_NAME, ensure_listfile, write_atomic};
use crate::install::{InstallStorage, open_install};
use crate::settings::Settings;
use crate::telemetry::outgoing_headers;

/// Creature tables copied raw into the export.
const CREATURE_TABLES: [&str; 7] = [
    "dbfilesclient/creature.db2",
    "dbfilesclient/creaturedisplayinfo.db2",
    "dbfilesclient/creaturedisplayinfoextra.db2",
    "dbfilesclient/creaturemodeldata.db2",
    "dbfilesclient/creaturemovementinfo.db2",
    "dbfilesclient/npcmodelitemslotdisplayinfo.db2",
    "dbfilesclient/npcssounds.db2",
];

/// Note written in every NPC record: the client addons do not carry routes.
const ROUTE_NOTE: &str =
    "No route or waypoint data is available in QuestieDB or OpenMap; route is null on purpose.";

/// Flags of the `npcs-3d` subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct Npcs3dArgs {
    /// Skip the raw 3D model export and write only the NPC records and tables.
    #[arg(long)]
    pub skip_models: bool,
    /// Maximum number of creature models to export, for a first trial.
    #[arg(long)]
    pub limit_models: Option<usize>,
    /// Export only these model `FileDataIDs` (repeatable), for diagnostics.
    #[arg(long = "only-model", value_name = "FDID")]
    pub only_model: Vec<u32>,
    /// Export only models: skip the NPC records and the raw tables.
    #[arg(long)]
    pub models_only: bool,
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Counters of one `npcs-3d` export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Npcs3dSummary {
    /// NPC records written.
    pub npcs: usize,
    /// Raw tables written.
    pub tables: usize,
    /// Creature models written.
    pub models: usize,
    /// Bytes written.
    pub bytes: u64,
}

/// Runs the `npcs-3d` export.
///
/// # Arguments
///
/// * `settings` - Environment settings; `NPCS3D_DIR` is the destination volume.
/// * `args` - The flags of the command.
///
/// # Returns
///
/// The counters of the export.
///
/// # Errors
///
/// Returns [`CliError::MissingEnv`] when `NPCS3D_DIR` is not set, [`CliError::Import`] for an unreadable TOC, listfile
/// or DB2 table, [`CliError::Read`] for a client read failure and [`CliError::Io`] for a failed write.
pub fn run_npcs3d(settings: &Settings, args: &Npcs3dArgs) -> Result<Npcs3dSummary, CliError> {
    let out = settings
        .npcs3d_dir
        .clone()
        .ok_or(CliError::MissingEnv("NPCS3D_DIR"))?;
    let npcs_dir = out.join("npcs");
    let tables_dir = out.join("tables");
    let models_dir = out.join("models");
    for dir in [&out, &npcs_dir, &tables_dir, &models_dir] {
        fs::create_dir_all(dir).map_err(|source| io_error(dir, source))?;
    }

    let listfile = load_export_listfile(settings)?;
    let (mut storage, build) = open_install(&settings.wow_root, &settings.wow_product)?;
    tracing::info!(
        event = "casc.ready",
        build = build.as_str(),
        product = settings.wow_product.as_str()
    );

    let mut bytes = 0_u64;
    let mut tables = Vec::new();
    let mut written_npcs = 0_usize;
    if !args.models_only {
        for name in CREATURE_TABLES {
            let Some(fdid) = listfile.fdid_of(name) else {
                tracing::warn!(event = "npcs3d.table_missing", table = name);
                continue;
            };
            let raw = match storage.read_fdid(fdid) {
                Ok(raw) => raw,
                Err(error) => {
                    if crate::stages::buildings::skip_reason(&error).is_some() {
                        tracing::warn!(
                            event = "npcs3d.table_unreadable",
                            table = name,
                            error_message = %error,
                        );
                        continue;
                    }
                    return Err(CliError::Read(error));
                }
            };
            let file = name.rsplit('/').next().unwrap_or(name);
            write_atomic(&tables_dir.join(file), &raw)?;
            bytes += raw.len() as u64;
            tables.push(Value::from(name));
        }

        let (npcs, spawns_by_npc) = load_npcs_with_spawns(&settings.wow_root)?;
        let positions = load_positions(settings, &mut storage, &listfile)?;
        for npc in &npcs {
            let record = npc_json(npc, spawns_by_npc.get(&npc.id), positions.as_ref());
            let payload = serde_json::to_vec(&record).map_err(|error| {
                CliError::Import(format!("cannot encode NPC {}: {error}", npc.id))
            })?;
            write_atomic(&npcs_dir.join(format!("{}.json", npc.id)), &payload)?;
            bytes += payload.len() as u64;
            written_npcs += 1;
        }
        tracing::info!(
            event = "npcs3d.records",
            npcs = written_npcs,
            tables = tables.len()
        );
    }

    let model_count = if args.skip_models {
        0
    } else {
        export_models(
            &mut storage,
            &listfile,
            &models_dir,
            args.limit_models,
            &args.only_model,
            &mut bytes,
        )?
    };

    let mut index = Map::new();
    index.insert("version".to_owned(), Value::from(1));
    index.insert("generatedAtMs".to_owned(), Value::from(now_ms()));
    index.insert("build".to_owned(), Value::from(build));
    index.insert("npcs".to_owned(), Value::from(written_npcs));
    index.insert("tables".to_owned(), Value::Array(tables.clone()));
    index.insert("models".to_owned(), Value::from(model_count));
    let table_count = tables.len();
    index.insert(
        "notes".to_owned(),
        Value::Array(vec![
            Value::from(ROUTE_NOTE),
            Value::from(
                "The tables are raw client DB2 bytes; model files are raw M2, skin and BLP assets.",
            ),
        ]),
    );
    let payload = serde_json::to_vec(&Value::Object(index))
        .map_err(|error| CliError::Import(format!("cannot encode npcs3d/index.json: {error}")))?;
    write_atomic(&out.join("index.json"), &payload)?;
    bytes += payload.len() as u64;

    tracing::info!(
        event = "npcs3d.summary",
        npcs = written_npcs,
        tables = table_count,
        models = model_count,
        bytes,
        output = out.display().to_string(),
    );
    Ok(Npcs3dSummary {
        npcs: written_npcs,
        tables: table_count,
        models: model_count,
        bytes,
    })
}

/// Loads the listfile entries the export needs: the creature tables and the creature assets.
///
/// # Arguments
///
/// * `settings` - Environment settings; the listfile lives in `cache_dir`.
///
/// # Returns
///
/// The filtered listfile.
///
/// # Errors
///
/// Returns [`CliError::Http`] when the download fails and [`CliError::Io`] when the cache cannot be read.
fn load_export_listfile(settings: &Settings) -> Result<Listfile, CliError> {
    let cache_file = settings.cache_dir.join("listfile").join(LISTFILE_NAME);
    let path = ensure_listfile(&cache_file, &outgoing_headers())?;
    let bytes = fs::read(&path).map_err(|source| io_error(&path, source))?;
    Ok(Listfile::parse(&bytes, |lowered| {
        let table = lowered.ends_with(".db2")
            && (CREATURE_TABLES.contains(&lowered)
                || lowered == "dbfilesclient/uimapassignment.db2");
        let asset = lowered.starts_with("creature/")
            && (lowered.ends_with(".m2")
                || lowered.ends_with(".skin")
                || lowered.ends_with(".blp"));
        table || asset
    }))
}

/// Position data needed to turn QuestieDB zone percentages into `(lat, lng)`.
struct Positions {
    /// QuestieDB zone resolver.
    resolver: ZoneResolver,
    /// `UiMapID` to assignment index.
    assignments: BTreeMap<i64, UiMapAssignmentRow>,
}

/// Loads the zone resolver and the `UiMapAssignment` index when the addon files and the client are present.
///
/// # Arguments
///
/// * `settings` - Environment settings.
/// * `storage` - Open CASC storage.
///
/// # Returns
///
/// The position data, or `None` when the lookups are missing (the export still writes the raw percentages).
///
/// # Errors
///
/// Returns [`CliError::Import`] when a zone file or the DB2 table cannot be decoded.
fn load_positions(
    settings: &Settings,
    storage: &mut InstallStorage,
    listfile: &Listfile,
) -> Result<Option<Positions>, CliError> {
    let area = resolve_addon_path(
        &settings.wow_root,
        &[
            "QuestieDB",
            "support",
            "Forever",
            "Zones",
            "areaIdToUiMapId.lua",
        ],
    );
    let subzone = resolve_addon_path(
        &settings.wow_root,
        &[
            "QuestieDB",
            "support",
            "Forever",
            "Zones",
            "subZoneToParentZone.lua",
        ],
    );
    if !area.is_file() || !subzone.is_file() {
        tracing::warn!(
            event = "npcs3d.positions_skipped",
            reason = "zone_lua_missing"
        );
        return Ok(None);
    }
    let Some(fdid) = listfile.fdid_of("dbfilesclient/uimapassignment.db2") else {
        tracing::warn!(event = "npcs3d.positions_skipped", reason = "db2_missing");
        return Ok(None);
    };
    let raw = storage.read_fdid(fdid)?;
    let decoded = decode_ui_map_assignments(&raw)
        .map_err(|error| CliError::Read(wowread::WowReadError::Table(error)))?;
    let assignments = index_zone_assignments(&decoded.rows, None);
    Ok(Some(Positions {
        resolver: load_zone_resolver(&read_text(&area)?, &read_text(&subzone)?),
        assignments,
    }))
}

/// Renders one NPC for `npcs/{id}.json`.
///
/// # Arguments
///
/// * `npc` - The decoded NPC.
/// * `spawns` - The spawn table, keyed by zone id.
/// * `positions` - The position lookups, when available.
///
/// # Returns
///
/// The JSON object.
fn npc_json(
    npc: &NpcRecord,
    spawns: Option<&Vec<(i64, Vec<(f64, f64)>)>>,
    positions: Option<&Positions>,
) -> Value {
    let mut object = Map::new();
    object.insert("id".to_owned(), Value::from(npc.id.to_string()));
    object.insert("name".to_owned(), Value::from(npc.name.clone()));
    object.insert(
        "subname".to_owned(),
        npc.subname.clone().map_or(Value::Null, Value::from),
    );
    object.insert("faction".to_owned(), Value::from(npc.faction));
    object.insert("category".to_owned(), Value::from(npc.category));
    object.insert(
        "serviceKind".to_owned(),
        npc.service_kind.map_or(Value::Null, Value::from),
    );
    object.insert("rank".to_owned(), Value::from(npc.rank.to_string()));
    object.insert(
        "npcFlags".to_owned(),
        Value::from(npc.npc_flags.to_string()),
    );
    object.insert("elite".to_owned(), Value::from((1..=3).contains(&npc.rank)));
    object.insert(
        "hostileTo".to_owned(),
        Value::Array(match npc.faction {
            "alliance" => vec![Value::from("horde")],
            "horde" => vec![Value::from("alliance")],
            _ => Vec::new(),
        }),
    );
    object.insert("route".to_owned(), Value::Null);
    object.insert("routeNote".to_owned(), Value::from(ROUTE_NOTE));
    object.insert(
        "spawns".to_owned(),
        Value::Array(spawn_json(spawns, positions)),
    );
    Value::Object(object)
}

/// Renders the spawn list of one NPC.
///
/// # Arguments
///
/// * `spawns` - The spawn table, keyed by zone id.
/// * `positions` - The position lookups, when available.
///
/// # Returns
///
/// One object per spawn, with the raw percentages and the derived `(lat, lng)` when possible.
fn spawn_json(
    spawns: Option<&Vec<(i64, Vec<(f64, f64)>)>>,
    positions: Option<&Positions>,
) -> Vec<Value> {
    let Some(spawns) = spawns else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (zone_id, coords) in spawns {
        let resolved = positions.and_then(|positions| {
            let ui_map_id = positions.resolver.resolve_uimap_id(*zone_id)?;
            let assignment = positions.assignments.get(&ui_map_id)?;
            Some((ui_map_id, assignment))
        });
        for (x_pct, y_pct) in coords {
            let mut spawn = Map::new();
            spawn.insert("zoneId".to_owned(), Value::from(*zone_id));
            spawn.insert("xPct".to_owned(), Value::from(*x_pct));
            spawn.insert("yPct".to_owned(), Value::from(*y_pct));
            if let Some((ui_map_id, assignment)) = resolved {
                let (wow_x, wow_y) = assignment.pct_to_wow_coords(*x_pct, *y_pct);
                let map_id = u32::try_from(assignment.map_id).ok();
                let lng_lat = map_id.and_then(|map_id| wow_to_lng_lat(map_id, wow_x, wow_y));
                spawn.insert("uiMapId".to_owned(), Value::from(ui_map_id));
                spawn.insert("mapId".to_owned(), map_id.map_or(Value::Null, Value::from));
                if let Some((lng, lat)) = lng_lat {
                    spawn.insert("lng".to_owned(), Value::from(lng));
                    spawn.insert("lat".to_owned(), Value::from(lat));
                }
            }
            out.push(Value::Object(spawn));
        }
    }
    out
}

/// Exports every creature model: the M2, its skins and its textures.
///
/// # Arguments
///
/// * `storage` - Open CASC storage.
/// * `listfile` - Filtered listfile with the creature assets.
/// * `models_dir` - Destination `models/` folder.
/// * `limit` - Optional cap, for a first trial.
/// * `bytes` - Running byte counter, updated in place.
///
/// # Returns
///
/// The number of models written.
///
/// # Errors
///
/// Returns [`CliError::Io`] when a directory cannot be created. A model that cannot be read is logged and skipped.
fn export_models(
    storage: &mut InstallStorage,
    listfile: &Listfile,
    models_dir: &Path,
    limit: Option<usize>,
    only: &[u32],
    bytes: &mut u64,
) -> Result<usize, CliError> {
    let mut models: Vec<(u32, String)> = listfile
        .entries()
        .filter(|(path, fdid)| {
            path.starts_with("creature/")
                && path.ends_with(".m2")
                && (only.is_empty() || only.contains(fdid))
        })
        .map(|(path, fdid)| (fdid, path.to_owned()))
        .collect();
    let extensions: std::collections::HashMap<u32, &'static str> = listfile
        .entries()
        .map(|(path, fdid)| (fdid, extension_of(path)))
        .collect();
    models.sort_by_key(|(fdid, _)| *fdid);
    let total = limit.map_or(models.len(), |limit| limit.min(models.len()));
    let mut written = 0_usize;
    for (fdid, path) in models.into_iter().take(total) {
        let model_dir = models_dir.join(fdid.to_string());
        fs::create_dir_all(&model_dir).map_err(|source| io_error(&model_dir, source))?;
        match export_one_model(storage, fdid, &path, &model_dir, &extensions) {
            Ok(size) => {
                *bytes += size;
                written += 1;
            }
            Err(error) => tracing::warn!(
                event = "npcs3d.model_skipped",
                file_data_id = fdid,
                path,
                error_message = %error,
            ),
        }
        if written.is_multiple_of(100) {
            tracing::info!(event = "npcs3d.model_progress", done = written, total);
        }
    }
    Ok(written)
}

/// Exports the files of one creature model.
///
/// # Arguments
///
/// * `storage` - Open CASC storage.
/// * `listfile` - Filtered listfile, for the file extensions.
/// * `fdid` - M2 `FileDataID`.
/// * `path` - M2 client path.
/// * `model_dir` - Destination folder of the model.
///
/// # Returns
///
/// The bytes written.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the M2 cannot be read or parsed and [`CliError::Io`] when a file cannot be written.
fn export_one_model(
    storage: &mut InstallStorage,
    fdid: u32,
    path: &str,
    model_dir: &Path,
    extensions: &std::collections::HashMap<u32, &'static str>,
) -> Result<u64, CliError> {
    let raw = storage.read_fdid(fdid)?;
    let m2 = parse_m2(&raw)?;
    let mut size = raw.len() as u64;
    write_atomic(&model_dir.join("model.m2"), &raw)?;
    for skin_fdid in &m2.skin_fdids {
        if *skin_fdid == 0 {
            continue;
        }
        if let Ok(skin) = storage.read_fdid(*skin_fdid) {
            size += skin.len() as u64;
            write_atomic(&model_dir.join(format!("skin-{skin_fdid}.skin")), &skin)?;
        }
    }
    let wanted: std::collections::HashSet<u32> = m2
        .texture_fdids
        .iter()
        .copied()
        .filter(|fdid| *fdid > 0)
        .collect();
    if !wanted.is_empty() {
        let local = storage.locate_local_fdids(&wanted)?;
        for (tex_fdid, ekey) in local {
            let Ok(texture) = storage.read_ekey(&ekey) else {
                continue;
            };
            let extension = extensions.get(&tex_fdid).copied().unwrap_or("blp");
            size += texture.len() as u64;
            write_atomic(
                &model_dir.join(format!("tex-{tex_fdid}.{extension}")),
                &texture,
            )?;
        }
    }
    let _ = path;
    Ok(size)
}

/// Returns the extension of a client asset path.
///
/// # Arguments
///
/// * `path` - Lowercase client path.
///
/// # Returns
///
/// `dds`, `png`, `m2`, `skin` or `blp` (the default).
fn extension_of(path: &str) -> &'static str {
    if path.ends_with(".dds") {
        "dds"
    } else if path.ends_with(".png") {
        "png"
    } else if path.ends_with(".m2") {
        "m2"
    } else if path.ends_with(".skin") {
        "skin"
    } else {
        "blp"
    }
}

/// Current Unix time in milliseconds.
///
/// # Returns
///
/// The value written in `index.json`.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Wraps an I/O error with the path it concerns.
///
/// # Arguments
///
/// * `path` - The path of the operation.
/// * `source` - The underlying error.
///
/// # Returns
///
/// The [`CliError::Io`] value.
fn io_error(path: &Path, source: std::io::Error) -> CliError {
    CliError::Io {
        path: path.display().to_string(),
        source,
    }
}
