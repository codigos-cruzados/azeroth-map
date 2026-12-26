//! The `route-data-db` stage: verifies `TILES_DIR/route/v1/` and loads it into Postgres.
//!
//! Port of `importer/src/wowmap_import/route_data_db.py`. Reuses `routedata::index::RouteIndex` and
//! `routedata::snapshot::Snapshot` so verification matches the Rust writer byte-for-byte.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use clap::Args;
use routedata::index::{RouteIndex, generation_input, hex16, hex64};
use routedata::snapshot::Snapshot;
use sha2::{Digest, Sha256};

use crate::db::required_url;
use crate::db::route_data::{RouteDataDbStats, load_generation};
use crate::error::CliError;
use crate::settings::Settings;
use crate::telemetry::elapsed_ms;

/// Subdirectory inside `TILES_DIR` holding the current route-data generation.
const ROUTE_SUBDIR: &str = "route/v1";

/// Name of the generation index file inside `route/v1/`.
const INDEX_FILENAME: &str = "index.json";

/// Flags of the `route-data-db` subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct RouteDataDbArgs {
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Loads `TILES_DIR/route/v1/` into Postgres in one transaction after verifying every file size and SHA-256 digest.
///
/// # Arguments
///
/// * `settings` - Environment settings requiring `tiles_dir` and `database_url`.
///
/// # Returns
///
/// Summary counters of the committed load.
///
/// # Errors
///
/// Returns [`CliError::Import`] when `index.json` is missing, malformed, fails generation/size/hash/path checks, fails
/// snapshot validation, or when the database write fails.
pub fn run(settings: &Settings) -> Result<RouteDataDbStats, CliError> {
    let started = Instant::now();
    let database_url = required_url(settings)?;
    let route_dir = settings.tiles_dir.join(ROUTE_SUBDIR);

    let outcome = (|| -> Result<(String, RouteDataDbStats), CliError> {
        let (index, snapshot) = load_and_verify_generation(&route_dir)?;
        let generation = index.generation.clone();
        let stats = load_generation(database_url, &index, &snapshot).map_err(CliError::from)?;
        Ok((generation, stats))
    })();

    match &outcome {
        Ok((generation, stats)) => {
            tracing::info!(
                event = "route_data.db_load",
                generation = generation.as_str(),
                innkeepers = stats.innkeepers as u64,
                innkeepers_unplaced = stats.innkeepers_unplaced as u64,
                display_baselines = stats.display_baselines as u64,
                duration_ms = elapsed_ms(started),
            );
        }
        Err(error) => {
            tracing::error!(
                event = "route_data.db_load_failed",
                error_message = %error,
            );
        }
    }
    outcome.map(|(_, stats)| stats)
}

/// Reads and verifies `index.json`, the snapshot, and every area grid file under `route_dir`.
///
/// # Arguments
///
/// * `route_dir` - Path to `TILES_DIR/route/v1/`.
///
/// # Returns
///
/// `(index, snapshot)` when every check passes.
///
/// # Errors
///
/// Returns [`CliError::Import`] listing every problem discovered in the generation.
pub fn load_and_verify_generation(route_dir: &Path) -> Result<(RouteIndex, Snapshot), CliError> {
    let index_path = route_dir.join(INDEX_FILENAME);
    if !index_path.is_file() {
        return Err(CliError::Import(format!(
            "route index not found at {}",
            index_path.display()
        )));
    }
    let index_bytes = fs::read(&index_path).map_err(|source| CliError::Io {
        path: index_path.display().to_string(),
        source,
    })?;
    let index = RouteIndex::parse(&index_bytes)
        .map_err(|errors| CliError::Import(format!("invalid route index: {errors}")))?;

    let area_hashes: Vec<(u32, &str)> = index
        .areas
        .iter()
        .map(|area| (area.map_id, area.sha256.as_str()))
        .collect();
    let gen_bytes = generation_input(
        &index.snapshot.sha256,
        &area_hashes,
        index.curated_version,
        index.curated_revision,
    )
    .map_err(|errors| CliError::Import(format!("invalid generation input: {errors}")))?;
    let expected_gen = hex16(&sha256_digest(&gen_bytes));
    if index.generation != expected_gen {
        return Err(CliError::Import(format!(
            "/generation: generation mismatch (expected {expected_gen}, got {})",
            index.generation
        )));
    }

    let snapshot_bytes = read_verified_file(
        route_dir,
        &index.snapshot.file,
        index.snapshot.bytes,
        &index.snapshot.sha256,
    )?;
    for area in &index.areas {
        read_verified_file(route_dir, &area.file, area.bytes, &area.sha256)?;
    }

    let snapshot = Snapshot::parse(&snapshot_bytes)
        .map_err(|errors| CliError::Import(format!("invalid route snapshot: {errors}")))?;
    let mut problems = Vec::new();
    if snapshot.build != index.build {
        problems.push(format!(
            "/build: snapshot build {:?} does not match index {:?}",
            snapshot.build, index.build
        ));
    }
    if snapshot.curated_version != index.curated_version {
        problems.push("/curatedVersion: snapshot curatedVersion does not match index".to_owned());
    }
    if snapshot.curated_revision != index.curated_revision {
        problems.push("/curatedRevision: snapshot curatedRevision does not match index".to_owned());
    }
    if !problems.is_empty() {
        return Err(CliError::Import(problems.join("; ")));
    }

    Ok((index, snapshot))
}

/// Reads one relative file inside `route_dir`, rejecting path escapes, wrong sizes, and SHA-256 mismatches.
fn read_verified_file(
    route_dir: &Path,
    relative: &str,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<Vec<u8>, CliError> {
    if is_path_escaping(relative) {
        return Err(CliError::Import(format!(
            "/{relative}: path escapes route/v1/"
        )));
    }
    let resolved_root = fs::canonicalize(route_dir).map_err(|source| CliError::Io {
        path: route_dir.display().to_string(),
        source,
    })?;
    let candidate = route_dir.join(relative);
    let resolved_candidate = fs::canonicalize(&candidate)
        .map_err(|_| CliError::Import(format!("/{relative}: referenced file is missing")))?;
    if !resolved_candidate.starts_with(&resolved_root) {
        return Err(CliError::Import(format!(
            "/{relative}: resolved path escapes route/v1/"
        )));
    }
    let bytes = fs::read(&resolved_candidate).map_err(|source| CliError::Io {
        path: resolved_candidate.display().to_string(),
        source,
    })?;
    let mut problems = Vec::new();
    if bytes.len() as u64 != expected_bytes {
        problems.push(format!(
            "/{relative}: size mismatch (expected {expected_bytes}, got {})",
            bytes.len()
        ));
    }
    let actual_sha = hex64(&sha256_digest(&bytes));
    if actual_sha != expected_sha256 {
        problems.push(format!(
            "/{relative}: sha256 mismatch (expected {expected_sha256}, got {actual_sha})"
        ));
    }
    if !problems.is_empty() {
        return Err(CliError::Import(problems.join("; ")));
    }
    Ok(bytes)
}

/// Returns whether a relative file path contains traversal, null bytes, backslashes, or roots.
fn is_path_escaping(file_name: &str) -> bool {
    if file_name.is_empty() || file_name.contains('\\') || file_name.contains('\0') {
        return true;
    }
    let path = Path::new(file_name);
    if path.is_absolute() {
        return true;
    }
    path.components()
        .any(|component| !matches!(component, Component::Normal(_)))
}

/// Computes the SHA-256 digest of `bytes`.
fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use routedata::index::FileRef;

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wowmap_route_data_db_{label}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_fixture_generation(dir: &Path, snapshot_bytes: &[u8]) -> RouteIndex {
        let snap_sha = hex64(&sha256_digest(snapshot_bytes));
        let snap_file = format!("snapshot-{}.json", &snap_sha[..16]);
        fs::write(dir.join(&snap_file), snapshot_bytes).expect("write snapshot");
        let snapshot: Snapshot = Snapshot::parse(snapshot_bytes).expect("parse snapshot fixture");
        let gen_bytes = generation_input(
            &snap_sha,
            &[],
            snapshot.curated_version,
            snapshot.curated_revision,
        )
        .expect("gen input");
        let index = RouteIndex {
            generation: hex16(&sha256_digest(&gen_bytes)),
            build: snapshot.build,
            curated_version: snapshot.curated_version,
            curated_revision: snapshot.curated_revision,
            snapshot: FileRef {
                file: snap_file,
                bytes: snapshot_bytes.len() as u64,
                sha256: snap_sha,
            },
            areas: Vec::new(),
        };
        fs::write(dir.join(INDEX_FILENAME), index.to_canonical_bytes()).expect("write index");
        index
    }

    #[test]
    fn missing_index_is_an_error() {
        let dir = temp_dir("missing");
        let err = load_and_verify_generation(&dir).expect_err("missing index");
        assert!(err.to_string().contains("not found"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_fixture_generation_passes_and_tampered_snapshot_fails() {
        let fixture = include_bytes!("../../../routedata/tests/fixtures/snapshot.example.json");
        let dir = temp_dir("valid");
        let index = write_fixture_generation(&dir, fixture);
        let (loaded_index, loaded_snap) =
            load_and_verify_generation(&dir).expect("valid generation");
        assert_eq!(loaded_index.generation, index.generation);
        assert_eq!(loaded_snap.build, index.build);

        // Tamper one byte -> hash mismatch.
        let mut tampered = fixture.to_vec();
        tampered[0] = b' ';
        fs::write(dir.join(&index.snapshot.file), tampered).expect("tamper snapshot");
        let err = load_and_verify_generation(&dir).expect_err("hash mismatch");
        assert!(err.to_string().contains("sha256 mismatch"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn generation_mismatch_path_escape_area_and_metadata_checks_are_enforced() {
        let fixture = include_bytes!("../../../routedata/tests/fixtures/snapshot.example.json");
        let dir = temp_dir("checks");
        let mut index = write_fixture_generation(&dir, fixture);
        index.generation = "0000000000000000".to_owned();
        fs::write(dir.join(INDEX_FILENAME), index.to_canonical_bytes()).expect("write bad gen");
        let err = load_and_verify_generation(&dir).expect_err("bad generation");
        assert!(err.to_string().contains("generation mismatch"));

        // Path traversal rejected by load_and_verify_generation (not only via private helper).
        let snap_bytes = fixture;
        let snap_sha = hex64(&sha256_digest(snap_bytes));
        for bad_file in ["../evil.json", "areas\\0-1234567890abcdef.warg"] {
            let area_dir = temp_dir("escape");
            let gen_bytes = generation_input(&snap_sha, &[(0, &snap_sha)], 1, 1).expect("gen");
            let bad_doc = serde_json::json!({
                "version": 1,
                "format": "wowmap-route-data",
                "generation": hex16(&sha256_digest(&gen_bytes)),
                "build": "0.0.0.00000",
                "curatedVersion": 1,
                "curatedRevision": 1,
                "snapshot": { "file": format!("snapshot-{}.json", &snap_sha[..16]), "bytes": snap_bytes.len(), "sha256": snap_sha },
                "areas": [{ "mapId": 0, "file": bad_file, "bytes": 1, "sha256": snap_sha, "cells": 1 }],
            });
            fs::write(
                area_dir.join(format!("snapshot-{}.json", &snap_sha[..16])),
                snap_bytes,
            )
            .expect("write snapshot");
            fs::write(
                area_dir.join(INDEX_FILENAME),
                serde_json::to_vec(&bad_doc).expect("json"),
            )
            .expect("write index");
            let escape_err = load_and_verify_generation(&area_dir).expect_err("path escape");
            assert!(
                escape_err.to_string().contains("invalid route index")
                    || escape_err.to_string().contains("path escapes")
            );
            let _ = fs::remove_dir_all(&area_dir);
        }

        // Size mismatch on snapshot rejected.
        let size_dir = temp_dir("size");
        let mut size_index = write_fixture_generation(&size_dir, fixture);
        size_index.snapshot.bytes += 1;
        fs::write(
            size_dir.join(INDEX_FILENAME),
            size_index.to_canonical_bytes(),
        )
        .expect("write index");
        let size_err = load_and_verify_generation(&size_dir).expect_err("size mismatch");
        assert!(size_err.to_string().contains("size mismatch"));
        let _ = fs::remove_dir_all(&size_dir);

        // Metadata mismatch between index and snapshot rejected.
        let meta_dir = temp_dir("meta");
        let mut meta_index = write_fixture_generation(&meta_dir, fixture);
        meta_index.build = "9.9.9.99999".to_owned();
        fs::write(
            meta_dir.join(INDEX_FILENAME),
            meta_index.to_canonical_bytes(),
        )
        .expect("write index");
        let meta_err = load_and_verify_generation(&meta_dir).expect_err("build mismatch");
        assert!(meta_err.to_string().contains("does not match index"));
        let _ = fs::remove_dir_all(&meta_dir);

        // Valid area file size/hash verification passes; corrupted area file fails.
        let area_ok_dir = temp_dir("area");
        let area_bytes = b"WARG-TEST";
        let area_sha = hex64(&sha256_digest(area_bytes));
        let area_file = format!("areas/0-{}.warg", &area_sha[..16]);
        fs::create_dir_all(area_ok_dir.join("areas")).expect("create areas");
        fs::write(area_ok_dir.join(&area_file), area_bytes).expect("write area");
        fs::write(
            area_ok_dir.join(format!("snapshot-{}.json", &snap_sha[..16])),
            snap_bytes,
        )
        .expect("write snapshot");
        let gen_area = generation_input(&snap_sha, &[(0, &area_sha)], 1, 1).expect("gen");
        let area_index = RouteIndex {
            generation: hex16(&sha256_digest(&gen_area)),
            build: "0.0.0.00000".to_owned(),
            curated_version: 1,
            curated_revision: 1,
            snapshot: FileRef {
                file: format!("snapshot-{}.json", &snap_sha[..16]),
                bytes: snap_bytes.len() as u64,
                sha256: snap_sha,
            },
            areas: vec![routedata::index::AreaFileRef {
                map_id: 0,
                file: area_file.clone(),
                bytes: area_bytes.len() as u64,
                sha256: area_sha,
                cells: 1,
            }],
        };
        fs::write(
            area_ok_dir.join(INDEX_FILENAME),
            area_index.to_canonical_bytes(),
        )
        .expect("write index");
        load_and_verify_generation(&area_ok_dir).expect("valid area generation");
        fs::write(area_ok_dir.join(&area_file), b"WARG-XXXX").expect("corrupt area");
        let area_err = load_and_verify_generation(&area_ok_dir).expect_err("corrupt area");
        assert!(area_err.to_string().contains("sha256 mismatch"));
        let _ = fs::remove_dir_all(&area_ok_dir);

        // Direct escaping check inside read_verified_file as well (validates containment without relying on RouteIndex regex).
        let direct_err = read_verified_file(&dir, "../outside.json", 1, "0".repeat(64).as_str())
            .expect_err("direct escape");
        assert!(direct_err.to_string().contains("path escapes"));

        let _ = fs::remove_dir_all(&dir);
    }
}
