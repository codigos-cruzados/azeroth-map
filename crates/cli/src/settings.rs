//! Environment contract of the importer. The variable names and defaults match the Python importer.

use std::path::PathBuf;

use crate::error::CliError;

/// Environment settings of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Folder that holds `Data/` and `.build.info` (`WOW_ROOT`). Opened read-only.
    pub wow_root: PathBuf,
    /// TACT product name (`WOW_PRODUCT`, default `wowf`).
    pub wow_product: String,
    /// Root of the tile volume (`TILES_DIR`).
    pub tiles_dir: PathBuf,
    /// Cache folder for the listfile (`CACHE_DIR`).
    pub cache_dir: PathBuf,
    /// Output folder for the offline `npcs-3d` export (`NPCS3D_DIR`).
    pub npcs3d_dir: Option<PathBuf>,
    /// Postgres connection string (`DATABASE_URL`). Optional unless the run writes rows.
    pub database_url: Option<String>,
    /// Size in MiB of the model cache of `collision-check` (`COLLISION_MODEL_CACHE_MIB`, default 512).
    pub collision_model_cache_mib: usize,
    /// Curated transport file (`ROUTE_CURATED_FILE`). Only `route-data` and `navmesh` need it.
    pub route_curated_file: Option<PathBuf>,
    /// Memory budget in MiB of the navmesh bake (`NAV_BAKE_MEMORY_MB`, default 6144).
    pub nav_bake_memory_mb: u64,
    /// Bake threads of the navmesh stage (`NAV_BAKE_THREADS`); `None` lets the memory formula decide.
    pub nav_bake_threads: Option<usize>,
}

/// Default of `NAV_BAKE_MEMORY_MB`.
const DEFAULT_NAV_BAKE_MEMORY_MB: u64 = 6144;

/// Default of `COLLISION_MODEL_CACHE_MIB`.
const DEFAULT_COLLISION_MODEL_CACHE_MIB: usize = 512;

/// Parses the value of `COLLISION_MODEL_CACHE_MIB`.
///
/// # Arguments
///
/// * `value` - The trimmed variable value, `None` when unset or empty.
///
/// # Returns
///
/// The size in MiB: 512 when the variable is unset.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when the value is not a positive integer.
pub fn parse_collision_model_cache_mib(value: Option<&str>) -> Result<usize, CliError> {
    let Some(text) = value else {
        return Ok(DEFAULT_COLLISION_MODEL_CACHE_MIB);
    };
    match text.parse::<usize>() {
        Ok(mib) if mib > 0 => Ok(mib),
        _ => Err(CliError::Usage(format!(
            "COLLISION_MODEL_CACHE_MIB must be a positive integer, got {text:?}"
        ))),
    }
}

/// Parses the value of `NAV_BAKE_MEMORY_MB`.
///
/// # Arguments
///
/// * `value` - The trimmed variable value, `None` when unset or empty.
///
/// # Returns
///
/// The budget in MiB: 6144 when the variable is unset.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when the value is not a positive integer.
pub fn parse_nav_bake_memory_mb(value: Option<&str>) -> Result<u64, CliError> {
    let Some(text) = value else {
        return Ok(DEFAULT_NAV_BAKE_MEMORY_MB);
    };
    match text.parse::<u64>() {
        Ok(mib) if mib > 0 => Ok(mib),
        _ => Err(CliError::Usage(format!(
            "NAV_BAKE_MEMORY_MB must be a positive integer, got {text:?}"
        ))),
    }
}

/// Parses the value of `NAV_BAKE_THREADS`.
///
/// # Arguments
///
/// * `value` - The trimmed variable value, `None` when unset or empty.
///
/// # Returns
///
/// The thread count, or `None` when the variable is unset.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when the value is not a positive integer.
pub fn parse_nav_bake_threads(value: Option<&str>) -> Result<Option<usize>, CliError> {
    let Some(text) = value else {
        return Ok(None);
    };
    match text.parse::<usize>() {
        Ok(threads) if threads > 0 => Ok(Some(threads)),
        _ => Err(CliError::Usage(format!(
            "NAV_BAKE_THREADS must be a positive integer, got {text:?}"
        ))),
    }
}

impl Settings {
    /// Reads the settings from the process environment.
    ///
    /// # Arguments
    ///
    /// * `require_database` - When true, `DATABASE_URL` must be set.
    ///
    /// # Returns
    ///
    /// The settings.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::MissingEnv`] for a missing `WOW_ROOT`, `TILES_DIR`, `CACHE_DIR`, or for a missing
    /// `DATABASE_URL` when `require_database` is set.
    pub fn from_env(require_database: bool) -> Result<Self, CliError> {
        Self::from_lookup(require_database, |name| std::env::var(name).ok())
    }

    /// Reads the settings from a custom lookup closure (used by unit tests).
    ///
    /// # Arguments
    ///
    /// * `require_database` - When true, `DATABASE_URL` must be set.
    /// * `lookup` - Returns the raw value of an environment variable, or `None`.
    ///
    /// # Returns
    ///
    /// The settings.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::MissingEnv`] for missing `WOW_ROOT`, `TILES_DIR`, `CACHE_DIR`, or `DATABASE_URL` when
    /// `require_database` is set.
    pub fn from_lookup(
        require_database: bool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, CliError> {
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let wow_root = get("WOW_ROOT").ok_or(CliError::MissingEnv("WOW_ROOT"))?;
        let tiles_dir = get("TILES_DIR").ok_or(CliError::MissingEnv("TILES_DIR"))?;
        let cache_dir = get("CACHE_DIR").ok_or(CliError::MissingEnv("CACHE_DIR"))?;
        let database_url = get("DATABASE_URL");
        if require_database && database_url.is_none() {
            return Err(CliError::MissingEnv("DATABASE_URL"));
        }
        Ok(Self {
            wow_root: PathBuf::from(wow_root),
            wow_product: get("WOW_PRODUCT").unwrap_or_else(|| "wowf".to_owned()),
            tiles_dir: PathBuf::from(tiles_dir),
            cache_dir: PathBuf::from(cache_dir),
            npcs3d_dir: get("NPCS3D_DIR").map(PathBuf::from),
            database_url,
            collision_model_cache_mib: DEFAULT_COLLISION_MODEL_CACHE_MIB,
            route_curated_file: get("ROUTE_CURATED_FILE").map(PathBuf::from),
            nav_bake_memory_mb: DEFAULT_NAV_BAKE_MEMORY_MB,
            nav_bake_threads: None,
        })
    }

    /// Reads settings for tile-only stages (`buildings-chunks`, `foliage-repack`, `foliage-lod0`) that need only
    /// `TILES_DIR`.
    ///
    /// # Returns
    ///
    /// Settings with `tiles_dir` populated and empty unused paths.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::MissingEnv`] when `TILES_DIR` is missing or empty.
    pub fn tiles_only_from_env() -> Result<Self, CliError> {
        let tiles_dir = required("TILES_DIR")?;
        Ok(Self {
            wow_root: PathBuf::new(),
            wow_product: optional("WOW_PRODUCT").unwrap_or_else(|| "wowf".to_owned()),
            tiles_dir: PathBuf::from(tiles_dir),
            cache_dir: PathBuf::new(),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: DEFAULT_COLLISION_MODEL_CACHE_MIB,
            route_curated_file: None,
            nav_bake_memory_mb: DEFAULT_NAV_BAKE_MEMORY_MB,
            nav_bake_threads: None,
        })
    }

    /// Reads settings for stages that need only `TILES_DIR` and `DATABASE_URL` (`route-data-db`).
    ///
    /// # Returns
    ///
    /// Settings with `tiles_dir` and `database_url` populated.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::MissingEnv`] when `TILES_DIR` or `DATABASE_URL` is missing or empty.
    pub fn tiles_and_db_from_env() -> Result<Self, CliError> {
        let tiles_dir = required("TILES_DIR")?;
        let database_url = required("DATABASE_URL")?;
        Ok(Self {
            wow_root: PathBuf::new(),
            wow_product: optional("WOW_PRODUCT").unwrap_or_else(|| "wowf".to_owned()),
            tiles_dir: PathBuf::from(tiles_dir),
            cache_dir: PathBuf::new(),
            npcs3d_dir: None,
            database_url: Some(database_url),
            collision_model_cache_mib: DEFAULT_COLLISION_MODEL_CACHE_MIB,
            route_curated_file: None,
            nav_bake_memory_mb: DEFAULT_NAV_BAKE_MEMORY_MB,
            nav_bake_threads: None,
        })
    }

    /// Applies `NAV_BAKE_MEMORY_MB` and `NAV_BAKE_THREADS` from the process environment.
    ///
    /// Only `navmesh` calls it, so a bad value never stops another subcommand.
    ///
    /// # Returns
    ///
    /// The settings with the bake budget and thread count read from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] when either variable is not a positive integer.
    pub fn with_nav_bake_from_env(mut self) -> Result<Self, CliError> {
        self.nav_bake_memory_mb =
            parse_nav_bake_memory_mb(optional("NAV_BAKE_MEMORY_MB").as_deref())?;
        self.nav_bake_threads = parse_nav_bake_threads(optional("NAV_BAKE_THREADS").as_deref())?;
        Ok(self)
    }

    /// Applies `COLLISION_MODEL_CACHE_MIB` from the process environment.
    ///
    /// Only `collision-check` calls it, so a bad value never stops another subcommand.
    ///
    /// # Returns
    ///
    /// The settings with the model cache size read from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] when the variable is not a positive integer.
    pub fn with_collision_cache_from_env(mut self) -> Result<Self, CliError> {
        self.collision_model_cache_mib =
            parse_collision_model_cache_mib(optional("COLLISION_MODEL_CACHE_MIB").as_deref())?;
        Ok(self)
    }
}

/// Reads a required variable, trimmed, rejecting empty values.
///
/// # Arguments
///
/// * `name` - The variable name.
///
/// # Returns
///
/// The trimmed value.
///
/// # Errors
///
/// Returns [`CliError::MissingEnv`] when the variable is unset or empty.
fn required(name: &'static str) -> Result<String, CliError> {
    optional(name).ok_or(CliError::MissingEnv(name))
}

/// Reads an optional variable, trimmed, treating empty values as unset.
///
/// # Arguments
///
/// * `name` - The variable name.
///
/// # Returns
///
/// The trimmed value, or `None` when unset or empty.
fn optional(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{
        parse_collision_model_cache_mib, parse_nav_bake_memory_mb, parse_nav_bake_threads,
    };
    use crate::error::CliError;

    #[test]
    fn nav_bake_values_default_and_accept_positive_integers() {
        assert_eq!(parse_nav_bake_memory_mb(None).unwrap(), 6144);
        assert_eq!(parse_nav_bake_memory_mb(Some("2048")).unwrap(), 2048);
        assert_eq!(parse_nav_bake_threads(None).unwrap(), None);
        assert_eq!(parse_nav_bake_threads(Some("4")).unwrap(), Some(4));
    }

    #[test]
    fn nav_bake_values_reject_zero_negative_and_text_as_usage_errors() {
        for bad in ["0", "-1", "many", "2.5", "99999999999999999999999"] {
            let memory = parse_nav_bake_memory_mb(Some(bad)).unwrap_err();
            assert!(matches!(memory, CliError::Usage(_)), "{bad}");
            let threads = parse_nav_bake_threads(Some(bad)).unwrap_err();
            assert!(matches!(threads, CliError::Usage(_)), "{bad}");
        }
    }

    #[test]
    fn cache_size_defaults_to_512_and_accepts_positive_integers() {
        assert_eq!(parse_collision_model_cache_mib(None).unwrap(), 512);
        assert_eq!(parse_collision_model_cache_mib(Some("64")).unwrap(), 64);
    }

    #[test]
    fn cache_size_rejects_zero_negative_and_text_as_usage_errors() {
        for bad in ["0", "-5", "lots", "1.5", "99999999999999999999999"] {
            let error = parse_collision_model_cache_mib(Some(bad)).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{bad}");
        }
    }
}
