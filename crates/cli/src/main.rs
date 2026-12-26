//! `wowmap-import`: reads the local `WoW` client read-only and writes the map tiles.
//!
//! This binary owns all I/O: the install, the listfile, the tile volume, the Postgres rows, the threads and the logs.
//! The pure parsers live in `wowread`, the pure transforms in `bakers`, navmesh in `navmesh`, route data in
//! `routedata`, and the headless GPU impostor bake in `impostor` and `basis`. Exit codes: `0` success, `1` runtime
//! failure, `2` usage or configuration error, `3` (only `navmesh`) published with failed ADTs.

#![allow(
    clippy::doc_markdown,
    clippy::too_many_lines,
    clippy::type_complexity,
    clippy::needless_pass_by_value,
    clippy::items_after_statements,
    clippy::unnecessary_wraps,
    clippy::struct_excessive_bools,
    clippy::too_many_arguments,
    clippy::manual_let_else,
    clippy::single_match_else,
    clippy::similar_names,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::map_entry,
    clippy::redundant_closure_for_method_calls
)]

mod addons;
mod cli;
mod collision_inputs;
mod collision_probes;
mod db;
mod error;
mod fs_io;
mod install;
mod obj_export;
mod progress;
mod settings;
mod stages;
mod telemetry;

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use bakers::world::LAYOUT;
use clap::Parser;

use crate::cli::{Cli, Command, FoliageScope, MapScope, RepackScope};
use crate::error::CliError;
use crate::settings::Settings;
use crate::stages::buildings::validate_map_ids;
use crate::stages::buildings_chunks::run_buildings_chunks;
use crate::stages::foliage::{FoliageOptions, run_foliage};
use crate::stages::foliage_lod0::{FoliageLod0Args, run_foliage_lod0};
use crate::stages::foliage_repack::{parse_pages_arg, run_foliage_repack};
use crate::stages::npcs::{NpcsArgs, run_npcs_import};
use crate::stages::npcs3d::{Npcs3dArgs, run_npcs3d};
use crate::telemetry::{Redactions, elapsed_ms, step};

/// Runs the command given on the command line and returns its exit code.
///
/// Every run is wrapped in a `step` span named after the subcommand, so its start, end, duration and any error are
/// logged with the trace context.
fn main() -> ExitCode {
    let cli = Cli::parse();
    let redactions = Redactions::new();
    let telemetry = match telemetry::init(log_file_of(&cli.command), redactions.clone()) {
        Ok(telemetry) => telemetry,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(1);
        }
    };

    let started = Instant::now();
    let outcome = step(step_name(&cli.command), || {
        dispatch(&cli.command, &redactions)
    });
    let code = match &outcome {
        Ok(()) => 0,
        Err(error) => exit_code(error),
    };
    tracing::info!(
        event = "run.end",
        exit_code = code,
        duration_ms = elapsed_ms(started)
    );
    telemetry.shutdown();
    ExitCode::from(code)
}

/// Runs one subcommand.
///
/// # Arguments
///
/// * `command` - The parsed subcommand.
/// * `redactions` - Shared set of values to hide from the logs; the install and tile paths are added here.
///
/// # Returns
///
/// `Ok(())` when the command finished.
///
/// Errors
///
/// Returns the error of the stage it runs.
fn dispatch(command: &Command, redactions: &Redactions) -> Result<(), CliError> {
    match command {
        Command::Terrain(scope) => run_map_scope(scope, redactions, stages::terrain::run_map),
        Command::Liquids(scope) => run_map_scope(scope, redactions, run_liquids_map),
        Command::Maelstrom(_) => {
            let settings = Settings::from_env(false)?;
            register_redactions(&settings, redactions);
            stages::maelstrom::run_maelstrom(&settings).map(|_| ())
        }
        Command::Dem(scope) => run_map_scope(scope, redactions, run_dem_map),
        Command::Buildings(scope) => run_map_scope(scope, redactions, run_buildings_map),
        Command::BuildingsChunks(_) => run_buildings_chunks_command(redactions),
        Command::Foliage(scope) => run_foliage_scope(scope, redactions),
        Command::FoliageLod0(args) => run_foliage_lod0_command(args, redactions),
        Command::FoliageRepack(scope) => run_repack(scope, redactions),
        Command::Npcs(args) => run_npcs(args, redactions),
        Command::Npcs3d(args) => run_npcs3d_command(args, redactions),
        Command::CollisionCheck(args) => {
            let settings = Settings::from_env(false)?.with_collision_cache_from_env()?;
            register_redactions(&settings, redactions);
            stages::collision_check::run(&settings, args)
        }
        Command::RouteData(args) => {
            let settings = Settings::from_env(false)?;
            register_redactions(&settings, redactions);
            stages::route_data::run(&settings, args).map(|_| ())
        }
        Command::RouteDataDb(_) => {
            let settings = Settings::tiles_and_db_from_env()?;
            register_redactions(&settings, redactions);
            stages::route_data_db::run(&settings).map(|_| ())
        }
        Command::Navmesh(args) => {
            let settings = Settings::from_env(false)?
                .with_collision_cache_from_env()?
                .with_nav_bake_from_env()?;
            register_redactions(&settings, redactions);
            stages::navmesh::run(&settings, args).map(|_| ())
        }
        Command::NavmeshCheck(args) => {
            let settings = Settings::from_env(false)?.with_collision_cache_from_env()?;
            register_redactions(&settings, redactions);
            stages::navmesh_check::run(&settings, args)
        }
    }
}

/// Runs the `liquids` stage for one map, refreshing its `maps` row when `write_db` is set.
fn run_liquids_map(settings: &Settings, map_id: u32, write_db: bool) -> Result<(), CliError> {
    stages::liquids::run_liquids(settings, map_id, write_db).map(|_| ())
}

/// Runs the `dem` stage for one map, refreshing its `maps` row when `write_db` is set.
fn run_dem_map(settings: &Settings, map_id: u32, write_db: bool) -> Result<(), CliError> {
    stages::dem::run_dem(settings, map_id, write_db).map(|_| ())
}

/// Runs the `buildings` stage for one map, refreshing its `maps` row when `write_db` is set.
fn run_buildings_map(settings: &Settings, map_id: u32, write_db: bool) -> Result<(), CliError> {
    stages::buildings::run_buildings(settings, map_id, write_db).map(|_| ())
}

/// Runs the `buildings-chunks` stage over `TILES_DIR/3d`.
fn run_buildings_chunks_command(redactions: &Redactions) -> Result<(), CliError> {
    let settings = Settings::tiles_only_from_env()?;
    register_redactions(&settings, redactions);
    run_buildings_chunks(&settings).map(|_| ())
}

/// Selects the map ids named by `--map-id` or `--all`.
fn select_maps(scope: &MapScope) -> Result<Vec<u32>, CliError> {
    match (scope.map_id, scope.all) {
        (Some(map_id), false) => Ok(vec![map_id]),
        (None, true) => Ok(LAYOUT.iter().map(|placement| placement.map_id).collect()),
        (None, false) => Err(CliError::Usage("pass --map-id <ID> or --all".to_owned())),
        (Some(_), true) => Err(CliError::Usage(
            "--map-id and --all cannot be combined".to_owned(),
        )),
    }
}

/// Runs a map-scoped stage for one map or every map in `LAYOUT`.
fn run_map_scope(
    scope: &MapScope,
    redactions: &Redactions,
    run_one: fn(&Settings, u32, bool) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let map_ids = select_maps(scope)?;
    let write_db = !scope.no_db;
    let settings = Settings::from_env(write_db)?;
    register_redactions(&settings, redactions);

    let mut failed = 0usize;
    for map_id in map_ids {
        if let Err(error) = run_one(&settings, map_id, write_db) {
            failed += 1;
            tracing::error!(event = "map.failed", map_id, error_message = %error);
        }
    }
    if failed > 0 {
        return Err(CliError::Import(format!("{failed} map(s) failed")));
    }
    Ok(())
}

/// Runs the `foliage` stage with its scope and flags.
fn run_foliage_scope(scope: &FoliageScope, redactions: &Redactions) -> Result<(), CliError> {
    let map_ids = select_maps(&scope.scope)?;
    validate_map_ids(&map_ids)?;
    let write_db = !scope.scope.no_db;
    let settings = Settings::from_env(write_db)?;
    register_redactions(&settings, redactions);
    let options = FoliageOptions {
        limit: scope.limit,
        views: scope.views,
        tile_size: scope.tile_size,
        max_layers: scope.max_layers,
        atlas: scope.atlas && !scope.no_atlas,
        meshes: scope.meshes,
        meshes_only: scope.meshes_only,
        write_bin: !scope.no_atlas_bin,
        workers: scope.workers,
    };
    run_foliage(&settings, &map_ids, write_db, &options).map(|_| ())
}

/// Runs the `foliage-lod0` stage over `TILES_DIR/foliage` or `--output`.
fn run_foliage_lod0_command(
    args: &FoliageLod0Args,
    redactions: &Redactions,
) -> Result<(), CliError> {
    let settings = Settings::tiles_only_from_env()?;
    register_redactions(&settings, redactions);
    let foliage_dir = args
        .output
        .clone()
        .unwrap_or_else(|| settings.tiles_dir.join("foliage"));
    run_foliage_lod0(&foliage_dir, args.max_trees).map(|_| ())
}

/// Runs the `foliage-repack` stage.
fn run_repack(scope: &RepackScope, redactions: &Redactions) -> Result<(), CliError> {
    let settings = Settings::tiles_only_from_env()?;
    register_redactions(&settings, redactions);
    let pages = scope.pages.as_deref().map(parse_pages_arg).transpose()?;
    run_foliage_repack(
        &settings.tiles_dir,
        scope.output.as_deref(),
        scope.layers_per_page.map(i64::from),
        scope.zstd_level,
        pages.as_deref(),
        scope.dry_run,
    )
    .map(|_| ())
}

/// Runs the `npcs` stage.
fn run_npcs(args: &NpcsArgs, redactions: &Redactions) -> Result<(), CliError> {
    let write_db = !args.no_db;
    let settings = Settings::from_env(write_db)?;
    register_redactions(&settings, redactions);
    run_npcs_import(&settings, write_db, args.include_enemies).map(|_| ())
}

/// Runs the `npcs-3d` export.
fn run_npcs3d_command(args: &Npcs3dArgs, redactions: &Redactions) -> Result<(), CliError> {
    let settings = Settings::from_env(false)?;
    register_redactions(&settings, redactions);
    run_npcs3d(&settings, args).map(|_| ())
}

/// Hides the install, tile, cache and database values from every later log line.
///
/// # Arguments
///
/// * `settings` - The settings whose paths and connection string are registered.
/// * `redactions` - Shared set of values to hide.
fn register_redactions(settings: &Settings, redactions: &Redactions) {
    redactions.add(&settings.wow_root.display().to_string(), "<WOW_ROOT>");
    redactions.add(&settings.tiles_dir.display().to_string(), "<TILES_DIR>");
    redactions.add(&settings.cache_dir.display().to_string(), "<CACHE_DIR>");
    if let Some(url) = &settings.database_url {
        redactions.add(url, "<DATABASE_URL>");
    }
    if let Some(npcs3d) = &settings.npcs3d_dir {
        redactions.add(&npcs3d.display().to_string(), "<NPCS3D_DIR>");
    }
}

/// The step name of a subcommand, matching the Python importer's root span names.
///
/// # Arguments
///
/// * `command` - The parsed subcommand.
///
/// # Returns
///
/// The name, for example `import.terrain`.
fn step_name(command: &Command) -> &'static str {
    match command {
        Command::Terrain(_) => "import.terrain",
        Command::Liquids(_) => "import.liquids",
        Command::Maelstrom(_) => "import.maelstrom",
        Command::Dem(_) => "import.dem",
        Command::Buildings(_) => "import.buildings",
        Command::BuildingsChunks(_) => "import.buildings_chunks",
        Command::Foliage(_) => "import.foliage",
        Command::FoliageLod0(_) => "import.foliage_lod0",
        Command::FoliageRepack(_) => "import.foliage_repack",
        Command::Npcs(_) => "import.npcs",
        Command::Npcs3d(_) => "import.npcs3d",
        Command::CollisionCheck(_) => "import.collision_check",
        Command::RouteData(_) => "import.route_data",
        Command::RouteDataDb(_) => "import.route_data_db",
        Command::Navmesh(_) => "import.navmesh",
        Command::NavmeshCheck(_) => "import.navmesh_check",
    }
}

/// The `--log-file` of a subcommand, if it was given.
///
/// # Arguments
///
/// * `command` - The parsed subcommand.
///
/// # Returns
///
/// The log file path, or `None`.
fn log_file_of(command: &Command) -> Option<&Path> {
    match command {
        Command::Terrain(scope)
        | Command::Liquids(scope)
        | Command::Dem(scope)
        | Command::Buildings(scope) => scope.log_file.as_deref(),
        Command::BuildingsChunks(args) => args.log_file.as_deref(),
        Command::Maelstrom(args) => args.log_file.as_deref(),
        Command::Foliage(scope) => scope.scope.log_file.as_deref(),
        Command::FoliageLod0(args) => args.log_file.as_deref(),
        Command::FoliageRepack(scope) => scope.log_file.as_deref(),
        Command::Npcs(args) => args.log_file.as_deref(),
        Command::Npcs3d(args) => args.log_file.as_deref(),
        Command::CollisionCheck(args) => args.log_file.as_deref(),
        Command::RouteData(args) => args.log_file.as_deref(),
        Command::RouteDataDb(args) => args.log_file.as_deref(),
        Command::Navmesh(args) => args.scope.log_file.as_deref(),
        Command::NavmeshCheck(_) => None,
    }
}

/// Maps an error to its process exit code: `2` for usage and configuration errors, `3` for a navmesh run that
/// published with failed ADTs, `1` for everything else.
///
/// # Arguments
///
/// * `error` - The error of the run.
///
/// # Returns
///
/// The exit code.
fn exit_code(error: &CliError) -> u8 {
    match error {
        CliError::MissingEnv(_) | CliError::Usage(_) => 2,
        CliError::NavmeshAdtFailures { .. } => 3,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::exit_code;
    use crate::error::CliError;

    #[test]
    fn route_data_errors_map_to_their_exit_codes() {
        assert_eq!(exit_code(&CliError::MissingEnv("ROUTE_CURATED_FILE")), 2);
        assert_eq!(
            exit_code(&CliError::Usage("bad curated file".to_owned())),
            2
        );
        assert_eq!(exit_code(&CliError::Import("lock held".to_owned())), 1);
    }

    #[test]
    fn navmesh_errors_map_to_their_exit_codes() {
        assert_eq!(
            exit_code(&CliError::Navmesh("the lock is held".to_owned())),
            1
        );
        assert_eq!(exit_code(&CliError::NavmeshAdtFailures { failed: 2 }), 3);
        assert_eq!(exit_code(&CliError::Usage("bad --adts".to_owned())), 2);
    }
}
