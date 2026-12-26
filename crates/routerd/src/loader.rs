//! Filesystem `WNAV` loader implementing [`router::AdtLoader`] with bounded scoped prepare threads.
//!
//! `FsLoader` reads `WNAV` files from `NAV_DIR/{mapId}/{file}` and calls [`NavWorld::prepare`] across at most
//! `prepare_threads` scoped threads (`std::thread::scope`). It never hashes `WNAV` files itself because
//! [`NavWorld::prepare`] checks the SHA-256 against the world specification.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use navmesh::{AdtKey, Generation, NavWorld, PreparedAdt};
use router::{AdtFile, AdtLoader, LoadError};

use crate::telemetry::elapsed_ms;

/// Outcome of loading and preparing one ADT file.
type LoadOutcome = (AdtKey, Result<PreparedAdt, LoadError>);

/// Reads `WNAV` files from `NAV_DIR` and prepares them into a [`NavWorld`] on scoped worker threads.
pub struct FsLoader {
    nav_dir: PathBuf,
    prepare_threads: usize,
    logged_errors: Mutex<HashSet<(u32, Generation, AdtKey)>>,
}

impl FsLoader {
    /// Creates a new filesystem loader rooted at `nav_dir`.
    ///
    /// # Arguments
    ///
    /// * `nav_dir` - Root directory holding per-map `{mapId}/` folders.
    /// * `prepare_threads` - Maximum number of concurrent scoped threads per [`AdtLoader::load`] call (clamped to at
    ///   least 1).
    #[must_use]
    pub fn new(nav_dir: PathBuf, prepare_threads: usize) -> Self {
        Self {
            nav_dir,
            prepare_threads: prepare_threads.max(1),
            logged_errors: Mutex::new(HashSet::new()),
        }
    }

    /// Loads and prepares one ADT file, emitting `tile.load` (debug) on success or `tile.error` (error, once per
    /// `(map_id, generation, adt)`) on failure.
    fn load_one(&self, world: &NavWorld, adt_file: &AdtFile) -> Result<PreparedAdt, LoadError> {
        let map_id = world.map_id();
        let generation = world.generation();
        let adt = adt_file.adt;
        let started = Instant::now();
        let path = self.nav_dir.join(map_id.to_string()).join(&adt_file.file);

        let bytes = match std::fs::read(&path) {
            Ok(data) => data,
            Err(err) => {
                self.log_tile_error_once(map_id, generation, adt, "read");
                return Err(LoadError::Read(err.kind().to_string()));
            }
        };

        let byte_count = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        match world.prepare(adt, bytes) {
            Ok(prepared) => {
                tracing::debug!(
                    event = "tile.load",
                    map_id,
                    ax = adt.ax,
                    ay = adt.ay,
                    bytes = byte_count,
                    duration_ms = elapsed_ms(started),
                );
                Ok(prepared)
            }
            Err(nav_err) => {
                self.log_tile_error_once(map_id, generation, adt, "prepare");
                Err(LoadError::Prepare(nav_err))
            }
        }
    }

    /// Emits `tile.error` at most once per `(map_id, generation, adt)`.
    fn log_tile_error_once(&self, map_id: u32, generation: Generation, adt: AdtKey, kind: &str) {
        let first_time = {
            let mut guard = self
                .logged_errors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.insert((map_id, generation, adt))
        };
        if first_time {
            tracing::error!(event = "tile.error", map_id, ax = adt.ax, ay = adt.ay, kind,);
        }
    }
}

impl AdtLoader for FsLoader {
    fn load(
        &self,
        world: &NavWorld,
        adts: &[AdtFile],
    ) -> Vec<(AdtKey, Result<PreparedAdt, LoadError>)> {
        if adts.is_empty() {
            return Vec::new();
        }

        let load_span = tracing::info_span!(
            "route.tiles.load",
            map_id = world.map_id(),
            count = adts.len(),
        );
        let _entered = load_span.enter();

        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let worker_count = self.prepare_threads.min(adts.len());
        let next_index = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<LoadOutcome>>> =
            Mutex::new((0..adts.len()).map(|_| None).collect());

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let thread_span = load_span.clone();
                let thread_dispatch = dispatch.clone();
                let next = &next_index;
                let out = &results;
                scope.spawn(move || {
                    tracing::dispatcher::with_default(&thread_dispatch, || {
                        let _span_guard = thread_span.enter();
                        loop {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            if idx >= adts.len() {
                                break;
                            }
                            let adt_file = &adts[idx];
                            let outcome = self.load_one(world, adt_file);
                            let mut guard = out.lock().unwrap_or_else(PoisonError::into_inner);
                            guard[idx] = Some((adt_file.adt, outcome));
                        }
                    });
                });
            }
        });

        let mut guard = results.lock().unwrap_or_else(PoisonError::into_inner);
        guard.drain(..).flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::PoisonError;

    use navmesh::{AdtKey, Generation, NavError, NavWorld};
    use router::{AdtFile, AdtLoader, LoadError};
    use serde_json::Value;

    use super::FsLoader;
    use crate::settings::{LogFormat, LogLevel};
    use crate::telemetry::with_test_subscriber;
    use crate::testkit::{TempDir, build_single_adt_world};

    fn captured_json(buf: &std::sync::Mutex<Vec<u8>>) -> Vec<Value> {
        let guard = buf.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(guard.clone())
            .expect("utf8 logs")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("json line"))
            .collect()
    }

    #[test]
    fn loads_valid_baked_wnav_file_and_logs_tile_load() {
        let dir = TempDir::new("loader-ok");
        let map_id = 0;
        let adt = AdtKey::new(32, 32).expect("valid adt");
        let built = build_single_adt_world(map_id, Generation(0x1111_2222_3333_4444), adt);

        let map_dir = dir.path().join(map_id.to_string()).join("t");
        std::fs::create_dir_all(&map_dir).expect("create map dir");
        std::fs::write(
            dir.path().join(map_id.to_string()).join(&built.file_name),
            &built.wnav_bytes,
        )
        .expect("write wnav");

        let world = NavWorld::new(built.spec).expect("create world");
        let loader = FsLoader::new(dir.path().to_path_buf(), 2);
        let adt_file = AdtFile {
            adt,
            file: built.file_name,
            bytes: u64::try_from(built.wnav_bytes.len()).expect("len"),
        };

        let (outcomes, buf) =
            with_test_subscriber(LogLevel::Debug, LogFormat::Json, "wowmap-router", || {
                let parent = tracing::info_span!("route.request");
                let _g = parent.enter();
                loader.load(&world, &[adt_file])
            });

        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].0, adt);
        assert!(outcomes[0].1.is_ok(), "expected prepared adt");

        let events = captured_json(&buf);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "tile.load");
        assert_eq!(events[0]["level"], "debug");
        assert_eq!(events[0]["map_id"], map_id);
        assert_eq!(events[0]["ax"], 32);
        assert_eq!(events[0]["ay"], 32);
        assert!(events[0]["trace_id"].is_string());
    }

    #[test]
    fn missing_file_returns_read_error_and_logs_tile_error_once() {
        let dir = TempDir::new("loader-missing");
        let map_id = 1;
        let adt = AdtKey::new(32, 32).expect("valid adt");
        let built = build_single_adt_world(map_id, Generation(0x2222_3333_4444_5555), adt);
        let world = NavWorld::new(built.spec).expect("create world");
        let loader = FsLoader::new(dir.path().to_path_buf(), 2);
        let adt_file = AdtFile {
            adt,
            file: built.file_name,
            bytes: u64::try_from(built.wnav_bytes.len()).expect("len"),
        };

        let ((first, second), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                let a = loader.load(&world, std::slice::from_ref(&adt_file));
                let b = loader.load(&world, std::slice::from_ref(&adt_file));
                (a, b)
            });

        match &first[0].1 {
            Err(LoadError::Read(kind)) => {
                assert!(!kind.is_empty());
                assert!(
                    !kind.contains(&dir.path().display().to_string()),
                    "read error must not leak path"
                );
            }
            other => panic!("expected LoadError::Read, got {other:?}"),
        }
        assert!(matches!(second[0].1, Err(LoadError::Read(_))));

        let events = captured_json(&buf);
        assert_eq!(events.len(), 1, "tile.error must log only once per ADT+gen");
        assert_eq!(events[0]["event"], "tile.error");
        assert_eq!(events[0]["kind"], "read");
        assert_eq!(events[0]["map_id"], map_id);
    }

    #[test]
    fn flipped_bytes_return_prepare_hash_mismatch() {
        let dir = TempDir::new("loader-corrupt");
        let map_id = 0;
        let adt = AdtKey::new(32, 32).expect("valid adt");
        let built = build_single_adt_world(map_id, Generation(0x3333_4444_5555_6666), adt);

        let mut corrupted = built.wnav_bytes.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xFF;

        let map_dir = dir.path().join(map_id.to_string()).join("t");
        std::fs::create_dir_all(&map_dir).expect("create map dir");
        std::fs::write(
            dir.path().join(map_id.to_string()).join(&built.file_name),
            &corrupted,
        )
        .expect("write corrupted wnav");

        let world = NavWorld::new(built.spec).expect("create world");
        let loader = FsLoader::new(dir.path().to_path_buf(), 2);
        let adt_file = AdtFile {
            adt,
            file: built.file_name,
            bytes: u64::try_from(corrupted.len()).expect("len"),
        };

        let (outcomes, buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                loader.load(&world, &[adt_file])
            });

        assert!(
            matches!(
                outcomes[0].1,
                Err(LoadError::Prepare(NavError::HashMismatch { .. }))
            ),
            "expected Prepare(HashMismatch), got {:?}",
            outcomes[0].1
        );

        let events = captured_json(&buf);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "tile.error");
        assert_eq!(events[0]["kind"], "prepare");
    }
}
