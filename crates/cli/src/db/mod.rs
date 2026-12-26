//! Postgres writes of the importer (`maps`, `npcs`, `map_points`, and route-data migration 006 tables).
//!
//! Every public function opens its own connection from `DATABASE_URL`, checks that the tables exist (the API's migrations
//! create them), runs its statements in one transaction and commits at the end, as the Python `with psycopg.connect()`
//! blocks do. Repeated statements use one prepared statement, which is what Python's `executemany` does.
//!
//! The connection string is never logged. Spans are created per call with the `db` name, so they join the W3C trace of
//! the run through the OpenTelemetry layer. Postgres does not receive the `traceparent` header.
//!
//! Connections use `NoTls`, with the `prefer` SSL mode that libpq also defaults to; a server that insists on TLS is not
//! reachable from this build.

pub mod maps;
pub mod npcs;
pub mod route_data;

use std::time::Duration;

use postgres::{Client, Config, NoTls, Transaction};
use thiserror::Error;

use crate::error::CliError;
use crate::settings::Settings;

/// Connect timeout of every connection, as the Python importer passes `connect_timeout=10`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Error of a database write.
#[derive(Debug, Error)]
pub enum DbError {
    /// A table the write needs is missing, so the API has not applied its migrations yet.
    #[error("{message}")]
    MigrationMissing {
        /// The message, the same text the Python importer raises.
        message: &'static str,
    },
    /// The connection string is invalid, or the connection could not be opened.
    #[error("could not connect to Postgres: {0}")]
    Connect(#[source] postgres::Error),
    /// A statement or a transaction step failed.
    #[error("database statement failed: {0}")]
    Statement(#[source] postgres::Error),
    /// A value does not fit the column it is written to (for example an id above the `integer` range).
    #[error("value of {field} does not fit its column: {value}")]
    Value {
        /// The column the value is written to, as `table.column`.
        field: &'static str,
        /// The value that does not fit.
        value: String,
    },
}

impl From<DbError> for CliError {
    /// Maps a database error to the import failure of the run (exit code 1), as the Python importer's `psycopg.Error` and
    /// `MigrationMissingError` fall into its generic failure branch.
    ///
    /// # Arguments
    ///
    /// * `error` - The database error.
    ///
    /// # Returns
    ///
    /// [`CliError::Import`] carrying the error's message.
    fn from(error: DbError) -> Self {
        CliError::Import(error.to_string())
    }
}

/// Converts a Python-width integer to the `integer` column of the database.
///
/// # Arguments
///
/// * `field` - The `table.column` the value is written to, for the error message.
/// * `value` - The value to convert.
///
/// # Returns
///
/// The value as `i32`.
///
/// # Errors
///
/// Returns [`DbError::Value`] when the value does not fit `i32`.
pub(crate) fn to_i32(field: &'static str, value: i128) -> Result<i32, DbError> {
    i32::try_from(value).map_err(|_| DbError::Value {
        field,
        value: value.to_string(),
    })
}

/// Converts a Python-width integer to the `bigint` column of the database.
///
/// # Arguments
///
/// * `field` - The `table.column` the value is written to, for the error message.
/// * `value` - The value to convert.
///
/// # Returns
///
/// The value as `i64`.
///
/// # Errors
///
/// Returns [`DbError::Value`] when the value does not fit `i64`.
pub(crate) fn to_i64(field: &'static str, value: i128) -> Result<i64, DbError> {
    i64::try_from(value).map_err(|_| DbError::Value {
        field,
        value: value.to_string(),
    })
}

/// Opens a connection from a connection string, with the importer's connect timeout.
///
/// # Arguments
///
/// * `database_url` - The Postgres connection string (`DATABASE_URL`).
///
/// # Returns
///
/// The connected client.
///
/// # Errors
///
/// Returns [`DbError::Connect`] when the string is invalid or the server cannot be reached.
pub(crate) fn connect(database_url: &str) -> Result<Client, DbError> {
    let mut config: Config = database_url.parse().map_err(DbError::Connect)?;
    config.connect_timeout(CONNECT_TIMEOUT);
    config.connect(NoTls).map_err(DbError::Connect)
}

/// Checks that the tables of a write exist, inside the write's transaction.
///
/// # Arguments
///
/// * `transaction` - The open transaction of the write.
/// * `check_sql` - A `SELECT` that returns one boolean: whether the tables exist.
/// * `message` - The error message when they do not.
///
/// # Errors
///
/// Returns [`DbError::MigrationMissing`] when the check is false, and [`DbError::Statement`] when the check fails.
pub(crate) fn ensure_tables(
    transaction: &mut Transaction<'_>,
    check_sql: &str,
    message: &'static str,
) -> Result<(), DbError> {
    let row = transaction
        .query_one(check_sql, &[])
        .map_err(DbError::Statement)?;
    let present: bool = row.try_get(0).map_err(DbError::Statement)?;
    if present {
        Ok(())
    } else {
        Err(DbError::MigrationMissing { message })
    }
}

/// Returns the connection string of a run that writes rows, or the importer's error when it is not set.
///
/// The Python importer raises `ImportFailedError("DATABASE_URL is not set")` at the same point. The value is never
/// logged.
///
/// # Arguments
///
/// * `settings` - Environment settings of the run.
///
/// # Returns
///
/// The connection string.
///
/// # Errors
///
/// Returns [`CliError::Import`] with the message `DATABASE_URL is not set` when the settings have no connection string.
pub(crate) fn required_url(settings: &Settings) -> Result<&str, CliError> {
    settings
        .database_url
        .as_deref()
        .ok_or_else(|| CliError::Import("DATABASE_URL is not set".to_owned()))
}
