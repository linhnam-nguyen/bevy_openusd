use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::semantic::store::migration;
use crate::semantic::store::schema::SCHEMA_VERSION;

const BUSY_TIMEOUT_MS: u64 = 5_000;
const PAGE_CACHE_SIZE_KIB: i64 = -16_384;
const JOURNAL_SIZE_LIMIT_BYTES: i64 = 67_108_864;
const WAL_AUTOCHECKPOINT_PAGES: i64 = 1_000;
const OPEN_LOCK_RETRY_DELAYS_MS: [u64; 4] = [25, 50, 100, 200];
const SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];
const INTEGRITY_TABLES: [&str; 9] = [
    "snapshots",
    "derived_indices",
    "derived_engineering_entities",
    "derived_type_instances",
    "derived_engineering_specs",
    "derived_occurrences",
    "derived_runtime_occurrence_map",
    "derived_dependencies",
    "derived_comparisons",
];

/// Outcome of opening a rebuildable on-disk derived semantic Turso database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DerivedStoreOpenStatus {
    OpenedExisting,
    RebuiltAfterCorruption,
}

pub(crate) struct TursoSemanticStore {
    pub(super) _database: turso::Database,
    pub(super) connection: turso::Connection,
}

impl TursoSemanticStore {
    pub(crate) async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        reject_database_symlinks(path)?;
        if path != Path::new(":memory:")
            && let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating Turso parent directory {}", parent.display()))?;
        }
        let path_string = path.to_string_lossy().into_owned();
        let database = open_turso_database_with_lock_retry(&path_string, path).await?;
        let mut connection = database
            .connect()
            .context("connecting to Turso semantic store")?;
        configure_connection_pragmas(&connection, path).await;
        migration::apply(&mut connection).await?;
        Ok(Self {
            _database: database,
            connection,
        })
    }

    /// Opens the derived Turso store and verifies schema and table readability.
    ///
    /// Rejects symlinks on the database path and its sidecars without following
    /// them. Only rebuilds an on-disk database file when the open or schema
    /// probe error is positively classified as structural corruption, invalid
    /// database format, or broken schema — never on transient lock, sharing,
    /// access, or unclassified I/O errors.
    pub(crate) async fn open_or_rebuild(
        path: impl AsRef<Path>,
    ) -> Result<(Self, DerivedStoreOpenStatus)> {
        let path = path.as_ref();
        reject_database_symlinks(path)?;

        let first_error = match Self::open(path).await {
            Ok(store) => match store.verify_open_schema().await {
                Ok(()) => return Ok((store, DerivedStoreOpenStatus::OpenedExisting)),
                Err(error) => {
                    drop(store);
                    error
                }
            },
            Err(error) => error,
        };

        if path == Path::new(":memory:")
            || path_is_directory(path)
            || is_transient_or_access_error(&first_error)
            || !is_database_corruption_error(&first_error)
        {
            return Err(first_error);
        }

        let rebuilt = Self::rebuild_corrupt_database(path)
            .await
            .with_context(|| {
                format!(
                    "rebuilding corrupt derived Turso store at {} after open failure: {first_error:#}",
                    path.display()
                )
            })?;
        Ok((rebuilt, DerivedStoreOpenStatus::RebuiltAfterCorruption))
    }

    pub(crate) async fn open_memory() -> Result<Self> {
        Self::open(":memory:").await
    }

    /// Removes only the derived database file and its sidecars, then opens and
    /// verifies a clean replacement.
    pub(in crate::semantic::store) async fn rebuild_corrupt_database(
        path: impl AsRef<Path>,
    ) -> Result<Self> {
        let path = path.as_ref();
        reject_database_symlinks(path)?;
        ensure!(
            path != Path::new(":memory:") && !path_is_directory(path),
            "cannot rebuild non-file Turso database path {}",
            path.display()
        );
        remove_derived_database_files(path)?;
        let store = Self::open(path).await?;
        store.verify_open_schema().await?;
        Ok(store)
    }

    /// Fast O(tables) schema version and B-tree root probe used on healthy opens
    /// without scanning every page of large derived caches.
    pub(in crate::semantic::store) async fn verify_open_schema(&self) -> Result<()> {
        let mut version_rows = self
            .connection
            .query(
                "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
                (),
            )
            .await
            .context("probing durable semantic schema_migrations table")?;
        let version_row = version_rows
            .next()
            .await
            .context("reading durable semantic schema_migrations row")?
            .context("durable semantic schema_migrations table is empty")?;
        let version = version_row
            .get::<i64>(0)
            .context("decoding durable semantic schema version")?;
        ensure!(
            version >= SCHEMA_VERSION,
            "durable semantic schema version {version} is older than expected {SCHEMA_VERSION}"
        );

        for table in INTEGRITY_TABLES {
            let mut rows = self
                .connection
                .query(&format!("SELECT 1 FROM {table} LIMIT 1"), ())
                .await
                .with_context(|| format!("probing durable semantic table '{table}'"))?;
            let _ = rows
                .next()
                .await
                .with_context(|| format!("reading probe row for durable table '{table}'"))?;
        }

        Ok(())
    }

    /// Verifies schema version, core/derived table readability, and full
    /// page-level database integrity (invoked on read/write error diagnosis).
    pub(in crate::semantic::store) async fn verify_integrity(&self) -> Result<()> {
        self.verify_open_schema().await?;

        match self.connection.query("PRAGMA integrity_check", ()).await {
            Ok(mut rows) => {
                if let Some(row) = rows
                    .next()
                    .await
                    .context("reading Turso integrity_check row")?
                {
                    let status = row
                        .get::<String>(0)
                        .context("decoding Turso integrity_check status")?;
                    ensure!(
                        status.eq_ignore_ascii_case("ok"),
                        "Turso integrity_check reported corruption: {status}"
                    );
                }
            }
            Err(error) => {
                let message = error.to_string().to_ascii_lowercase();
                if !message.contains("unsupported") && !message.contains("not implemented") {
                    return Err(error).context("running Turso PRAGMA integrity_check");
                }
            }
        }

        Ok(())
    }
}

async fn open_turso_database_with_lock_retry(
    path_string: &str,
    path: &Path,
) -> Result<turso::Database> {
    let mut attempt = 0usize;
    loop {
        match turso::Builder::new_local(path_string).build().await {
            Ok(database) => return Ok(database),
            Err(error) => {
                let wrapped = anyhow::Error::new(error).context(format!(
                    "opening Turso semantic store at {}",
                    path.display()
                ));
                if path != Path::new(":memory:")
                    && attempt < OPEN_LOCK_RETRY_DELAYS_MS.len()
                    && is_lock_contention_error(&wrapped)
                {
                    let delay = Duration::from_millis(OPEN_LOCK_RETRY_DELAYS_MS[attempt]);
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(wrapped);
            }
        }
    }
}

fn is_lock_contention_error(error: &anyhow::Error) -> bool {
    const LOCK_PATTERNS: [&str; 12] = [
        "database is locked",
        "database table is locked",
        "database schema is locked",
        "sqlite_busy",
        "sqlite_locked",
        "sharing violation",
        "lock violation",
        "being used by another process",
        "file is locked",
        "locking error",
        "os error 32",
        "os error 33",
    ];
    for cause in error.chain() {
        if let Some(turso_err) = cause.downcast_ref::<turso::Error>() {
            return match turso_err {
                turso::Error::Busy(_) | turso::Error::BusySnapshot(_) => true,
                turso::Error::IoError(kind, _) => matches!(
                    kind,
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::ResourceBusy
                ),
                turso::Error::Readonly(_) | turso::Error::Corrupt(_) | turso::Error::NotAdb(_) => {
                    false
                }
                _ => {
                    let msg = turso_err.to_string().to_ascii_lowercase();
                    LOCK_PATTERNS.iter().any(|pattern| msg.contains(pattern))
                }
            };
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && (matches!(
                io_err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::ResourceBusy
            ) || matches!(io_err.raw_os_error(), Some(32 | 33)))
        {
            return true;
        }
    }
    let root_message = error.root_cause().to_string().to_ascii_lowercase();
    LOCK_PATTERNS
        .iter()
        .any(|pattern| root_message.contains(pattern))
}

async fn execute_best_effort_pragma(
    connection: &turso::Connection,
    path: &Path,
    name: &str,
    sql: &str,
) {
    if let Err(error) = connection.execute(sql, ()).await {
        let message = error.to_string().to_ascii_lowercase();
        if !message.contains("unsupported") && !message.contains("not implemented") {
            log::debug!(
                "[semantic-store] best-effort PRAGMA {name} failed for {}: {error}",
                path.display()
            );
        }
    }
}

async fn configure_connection_pragmas(connection: &turso::Connection, path: &Path) {
    let _ = connection.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));
    execute_best_effort_pragma(
        connection,
        path,
        "busy_timeout",
        &format!("PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}"),
    )
    .await;
    execute_best_effort_pragma(
        connection,
        path,
        "cache_size",
        &format!("PRAGMA cache_size = {PAGE_CACHE_SIZE_KIB}"),
    )
    .await;
    if path != Path::new(":memory:") {
        execute_best_effort_pragma(
            connection,
            path,
            "journal_size_limit",
            &format!("PRAGMA journal_size_limit = {JOURNAL_SIZE_LIMIT_BYTES}"),
        )
        .await;
        execute_best_effort_pragma(
            connection,
            path,
            "wal_autocheckpoint",
            &format!("PRAGMA wal_autocheckpoint = {WAL_AUTOCHECKPOINT_PAGES}"),
        )
        .await;
    }
}

/// Returns `true` when `error` represents a transient lock/busy condition or
/// filesystem access/read-only restriction rather than database file corruption.
///
/// Inspects typed `turso::Error`, typed `std::io::Error` causes, and the
/// innermost `root_cause()` rather than outer path-bearing `anyhow` context
/// wrappers, so a corrupt database inside a directory named e.g.
/// `busy-readonly-project` is never misclassified as transient or read-only.
pub(in crate::semantic::store) fn is_transient_or_access_error(error: &anyhow::Error) -> bool {
    const ROOT_CAUSE_PATTERNS: [&str; 22] = [
        "database is locked",
        "database table is locked",
        "database schema is locked",
        "sqlite_busy",
        "sqlite_locked",
        "sqlite_readonly",
        "readonly database",
        "read-only file system",
        "read-only filesystem",
        "permission denied",
        "access is denied",
        "sharing violation",
        "lock violation",
        "being used by another process",
        "file is locked",
        "locking error",
        "cannot acquire",
        "os error 5",
        "os error 32",
        "os error 33",
        "busy",
        "locked",
    ];
    for cause in error.chain() {
        if let Some(turso_err) = cause.downcast_ref::<turso::Error>() {
            return match turso_err {
                turso::Error::Busy(_)
                | turso::Error::BusySnapshot(_)
                | turso::Error::Readonly(_)
                | turso::Error::Interrupt(_) => true,
                turso::Error::IoError(kind, _) => matches!(
                    kind,
                    std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::ResourceBusy
                ),
                turso::Error::Corrupt(_) | turso::Error::NotAdb(_) => false,
                _ => {
                    let msg = turso_err.to_string().to_ascii_lowercase();
                    ROOT_CAUSE_PATTERNS
                        .iter()
                        .any(|pattern| msg.contains(pattern))
                }
            };
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && (matches!(
                io_err.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::ResourceBusy
            ) || matches!(io_err.raw_os_error(), Some(5 | 32 | 33)))
        {
            return true;
        }
    }
    let root_message = error.root_cause().to_string().to_ascii_lowercase();
    ROOT_CAUSE_PATTERNS
        .iter()
        .any(|pattern| root_message.contains(pattern))
}

/// Returns `true` only when `error` is positively classified as structural
/// database corruption, an invalid database file format, or a broken /
/// incompatible schema. Transient, lock, sharing-violation, access, and
/// unclassified I/O errors return `false` so valid caches are never destroyed.
pub(in crate::semantic::store) fn is_database_corruption_error(error: &anyhow::Error) -> bool {
    const CORRUPTION_PATTERNS: [&str; 22] = [
        "corrupt",
        "malformed",
        "file is not a database",
        "not a database",
        "notadb",
        "invalid value of database header",
        "database header",
        "header does not exist",
        "bad header",
        "unsupported file format",
        "file is encrypted",
        "decryption failed for page",
        "checksum mismatch",
        "short read on page",
        "short read on wal frame",
        "wal frame page mismatch",
        "no such table",
        "no such column",
        "schema_migrations table is empty",
        "durable semantic schema version",
        "turso integrity_check reported corruption",
        "durable semantic entity rows do not match",
    ];

    if is_transient_or_access_error(error) {
        return false;
    }

    for cause in error.chain() {
        if let Some(turso_err) = cause.downcast_ref::<turso::Error>() {
            return match turso_err {
                turso::Error::Corrupt(_) | turso::Error::NotAdb(_) => true,
                turso::Error::IoError(_, _)
                | turso::Error::Busy(_)
                | turso::Error::BusySnapshot(_)
                | turso::Error::Readonly(_)
                | turso::Error::Interrupt(_) => false,
                _ => {
                    let msg = turso_err.to_string().to_ascii_lowercase();
                    CORRUPTION_PATTERNS
                        .iter()
                        .any(|pattern| msg.contains(pattern))
                }
            };
        }
        if cause.downcast_ref::<std::io::Error>().is_some() {
            return false;
        }
    }

    let root_message = error.root_cause().to_string().to_ascii_lowercase();
    CORRUPTION_PATTERNS
        .iter()
        .any(|pattern| root_message.contains(pattern))
}

fn reject_database_symlinks(path: &Path) -> Result<()> {
    if path == Path::new(":memory:") {
        return Ok(());
    }
    reject_symlink_path(path)?;
    for suffix in SIDECAR_SUFFIXES {
        let sidecar = append_suffix(path, suffix);
        reject_symlink_path(&sidecar)?;
    }
    Ok(())
}

fn reject_symlink_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to follow symlink at derived semantic database path {}",
                path.display()
            );
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "inspecting derived semantic database path {}",
                path.display()
            )
        }),
    }
}

fn path_is_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn remove_derived_database_files(path: &Path) -> Result<()> {
    remove_regular_file_if_present(path)?;
    for suffix in SIDECAR_SUFFIXES {
        let sidecar = append_suffix(path, suffix);
        remove_regular_file_if_present(&sidecar)?;
    }
    Ok(())
}

fn remove_regular_file_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to remove symlink at derived semantic database path {}",
                path.display()
            );
        }
        Ok(meta) if meta.is_file() => fs::remove_file(path)
            .with_context(|| format!("removing corrupt derived database file {}", path.display())),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("inspecting derived database file {}", path.display())),
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = OsString::from(path.as_os_str());
    raw.push(suffix);
    PathBuf::from(raw)
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/semantic_store/turso/connection_test_support.rs"]
mod test_support;
