//! Error type of the impostor baker.

use std::path::PathBuf;

use thiserror::Error;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, ImpostorError>;

/// Error returned by the impostor baker.
#[derive(Debug, Error)]
pub enum ImpostorError {
    /// No GPU adapter or device could be created, or a GPU operation (submit, poll, map) failed.
    #[error("GPU error: {0}")]
    Gpu(String),
    /// An input does not satisfy the preconditions of a bake step (sizes, counts, layer ranges, mesh arrays).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// A species has no usable texture, or more textures than the atlas grid supports.
    #[error("texture atlas error: {0}")]
    Atlas(String),
    /// Basis Universal encoding or transcoding failed.
    #[error("Basis Universal failed: {0}")]
    Basis(String),
    /// A KTX2 container could not be encoded.
    #[error("container encoding failed: {0}")]
    Encode(#[from] bakers::EncodeError),
    /// Writing a page file failed.
    #[error("I/O failed for {path}: {source}")]
    Io {
        /// Path that could not be written or renamed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

/// Wraps an I/O error with the path it concerns.
///
/// # Arguments
///
/// * `path` - The file that was being written or renamed.
/// * `source` - The I/O error.
///
/// # Returns
///
/// An [`ImpostorError::Io`] carrying both values.
pub fn io_error(path: impl Into<PathBuf>, source: std::io::Error) -> ImpostorError {
    ImpostorError::Io {
        path: path.into(),
        source,
    }
}
