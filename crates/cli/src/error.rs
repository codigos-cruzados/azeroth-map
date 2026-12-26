//! Error type of the `cli` crate.

use thiserror::Error;

/// Error of a command run. Each variant maps to a process exit code in `main`.
#[derive(Debug, Error)]
pub enum CliError {
    /// A required environment variable is missing or empty. Exit code 2.
    #[error("environment variable {0} is required")]
    MissingEnv(&'static str),
    /// The command line asks for something that cannot run. Exit code 2.
    #[error("usage: {0}")]
    Usage(String),
    /// The import could not produce a consistent result. Exit code 1.
    #[error("import failed: {0}")]
    Import(String),
    /// The navmesh stage stopped before it published anything: a held lock, an unreadable index, a gather setup
    /// problem, a hazard-set mismatch or an I/O failure. Exit code 1.
    #[error("navmesh bake failed: {0}")]
    Navmesh(String),
    /// The navmesh stage published, but some ADTs failed; each is listed in the index and the report. Exit code 3.
    #[error("navmesh bake published with {failed} failed ADT(s)")]
    NavmeshAdtFailures {
        /// Number of ADTs that failed, summed over the selected maps.
        failed: u32,
    },
    /// A reader of the client files failed. Exit code 1.
    #[error(transparent)]
    Read(#[from] wowread::WowReadError),
    /// An encoder or a layout check failed. Exit code 1.
    #[error(transparent)]
    Encode(#[from] bakers::EncodeError),
    /// A file operation failed. The path is redacted from the logs by the telemetry layer. Exit code 1.
    #[error("I/O error on {path}: {source}")]
    Io {
        /// The path the operation used.
        path: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// An HTTP request failed. Exit code 1.
    #[error("HTTP request failed: {0}")]
    Http(String),
    /// The tracing subscriber could not be installed. Exit code 1.
    #[error("telemetry setup failed: {0}")]
    Telemetry(String),
}
