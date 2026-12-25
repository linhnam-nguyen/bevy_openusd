//! Cross-process OS-locked cache pin leases protecting active readers and
//! in-flight builders from concurrent garbage collection.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use usd_model::{BlobId, HashDigest};
use uuid::Uuid;

use crate::cache::gc::safe_remove_cache_file;
use crate::cache::is_valid_lower_hex_64;
use crate::cache::sync::{
    qualified_cache_root, qualify_cache_directory, qualify_cache_entry, unix_now_secs,
    with_cache_lock, write_bytes_atomic_durable,
};
use crate::project::storage::ProjectStorageLayout;

const LEGACY_PIN_RECORD_SCHEMA_VERSION: u16 = 1;
const PIN_RECORD_SCHEMA_VERSION: u16 = 2;

/// Persisted pin record protecting active readers and in-flight builders
/// across processes from concurrent garbage collection.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CachePinRecord {
    pub(crate) schema_version: u16,
    pub(crate) pin_id: String,
    pub(crate) owner_pid: u32,
    pub(crate) revision_keys: Vec<String>,
    pub(crate) blob_ids: Vec<BlobId>,
    pub(crate) created_at_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) integrity: Option<HashDigest>,
}

impl CachePinRecord {
    fn validate_shape(&self) -> Result<()> {
        ensure!(
            matches!(
                self.schema_version,
                LEGACY_PIN_RECORD_SCHEMA_VERSION | PIN_RECORD_SCHEMA_VERSION
            ),
            "unsupported cache pin schema version {}",
            self.schema_version
        );
        ensure!(
            Uuid::parse_str(&self.pin_id).is_ok(),
            "invalid cache pin id"
        );
        for key in &self.revision_keys {
            ensure!(is_valid_lower_hex_64(key), "invalid cache pin revision key");
        }
        for id in &self.blob_ids {
            ensure!(is_valid_lower_hex_64(&id.0), "invalid cache pin blob id");
        }
        Ok(())
    }

    fn compute_integrity(&self) -> Result<HashDigest> {
        // The serialized tuple has explicit field boundaries and stable order;
        // it excludes only the integrity field itself. This is a corruption
        // checksum, not authentication against deliberate rewrites.
        let bytes = serde_json::to_vec(&(
            self.schema_version,
            &self.pin_id,
            self.owner_pid,
            &self.revision_keys,
            &self.blob_ids,
            self.created_at_unix_secs,
        ))
        .context("encode cache pin integrity fields")?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"nemeton.cache-pin-integrity.v2\0");
        hasher.update(&bytes);
        Ok(HashDigest::new(*hasher.finalize().as_bytes()))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.validate_shape()?;
        ensure!(
            self.schema_version == PIN_RECORD_SCHEMA_VERSION,
            "legacy cache pin has no root integrity proof"
        );
        ensure!(
            self.integrity == Some(self.compute_integrity()?),
            "cache pin integrity mismatch"
        );
        Ok(())
    }
}

/// A live lease holds an OS lock on a unique sidecar, while its immutable JSON
/// reference record remains readable on every platform. Closing the handle
/// releases the lease, including on process exit; Drop does not acquire a mutex
/// or remove files. A collector can distinguish abandoned leases from active
/// ones without PID reuse or a timeout heuristic.
#[derive(Debug)]
pub(crate) struct CachePinGuard {
    pin_id: String,
    _lease: File,
}

impl CachePinGuard {
    pub(crate) fn acquire(
        project_root: &Path,
        revision_keys: Vec<String>,
        blob_ids: Vec<BlobId>,
    ) -> Result<Self> {
        with_cache_lock(project_root, "pin", || {
            let pin_id = Uuid::new_v4().to_string();
            let pins_dir = ProjectStorageLayout::new(project_root).cache_pins_dir();
            qualify_cache_directory(&pins_dir, true)?;
            let cache_root =
                qualified_cache_root(project_root, false)?.context("missing cache root")?;
            qualify_cache_entry(&cache_root, &pins_dir)?;
            let mut record = CachePinRecord {
                schema_version: PIN_RECORD_SCHEMA_VERSION,
                pin_id: pin_id.clone(),
                owner_pid: std::process::id(),
                revision_keys,
                blob_ids,
                created_at_unix_secs: unix_now_secs(),
                integrity: None,
            };
            record.integrity = Some(record.compute_integrity()?);
            record.validate()?;
            let lease_path = pins_dir.join(format!("{pin_id}.lease"));
            let lease = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&lease_path)
                .context("create unique cache pin lease")?;
            lease.lock().context("lock cache pin lease")?;
            let pin_file = pins_dir.join(format!("{pin_id}.json"));
            let temporary = pins_dir.join(format!(".pin.{pin_id}.tmp"));
            let bytes = serde_json::to_vec_pretty(&record).context("serialize cache pin record")?;
            write_bytes_atomic_durable(&temporary, &pin_file, &bytes)?;
            Ok(Self {
                pin_id,
                _lease: lease,
            })
        })
    }

    pub(crate) fn pin_id(&self) -> &str {
        &self.pin_id
    }
}

/// Inspect leases under the same Project transaction as GC and pin admission.
/// Invalid or pre-migration active records remain protected by aborting
/// collection. Once all pin entries validate cleanly, inactive current-schema
/// pin records (`.json` first, then `.lease`) and unlocked orphan `.lease`
/// files are removed so stale leases cannot accumulate unboundedly.
pub(crate) fn load_active_pins(project_root: &Path) -> Result<Vec<CachePinRecord>> {
    let Some(cache_root) = qualified_cache_root(project_root, false)? else {
        return Ok(Vec::new());
    };
    with_cache_lock(project_root, "pin", || {
        let pins_dir = ProjectStorageLayout::new(project_root).cache_pins_dir();
        if !qualify_cache_directory(&pins_dir, false)? {
            return Ok(Vec::new());
        }
        let entries = match fs::read_dir(&pins_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("read cache pin directory"),
        };
        qualify_cache_entry(&cache_root, &pins_dir)?;
        let mut active = Vec::new();
        let mut records = BTreeSet::new();
        let mut leases = Vec::new();
        let mut stale_v2_pins = Vec::<(PathBuf, PathBuf)>::new();
        let mut stale_orphan_leases = Vec::<PathBuf>::new();
        for entry in entries {
            let path = entry?.path();
            let extension = path.extension().and_then(|ext| ext.to_str());
            if !matches!(extension, Some("json" | "lease")) {
                continue;
            }
            ensure!(
                qualify_cache_entry(&cache_root, &path)?.is_file(),
                "invalid cache pin entry type"
            );
            let name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .context("invalid cache pin locator")?;
            ensure!(Uuid::parse_str(name).is_ok(), "invalid cache pin locator");
            if extension == Some("lease") {
                leases.push((name.to_owned(), path));
                continue;
            }
            let record: CachePinRecord =
                serde_json::from_slice(&fs::read(&path)?).context("decode cache pin record")?;
            record.validate_shape()?;
            ensure!(name == record.pin_id, "cache pin locator mismatch");
            let lease_path = pins_dir.join(format!("{}.lease", record.pin_id));
            ensure!(
                qualify_cache_entry(&cache_root, &lease_path)?.is_file(),
                "invalid cache pin lease"
            );
            let lease = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lease_path)?;
            records.insert(record.pin_id.clone());
            match lease.try_lock() {
                Ok(()) => {
                    drop(lease);
                    // A legacy record can be ignored only when its exact lease
                    // is proved inactive. Do not rewrite or delete its bytes.
                    if record.schema_version == PIN_RECORD_SCHEMA_VERSION {
                        record.validate()?;
                        stale_v2_pins.push((path, lease_path));
                    }
                }
                Err(TryLockError::WouldBlock) => {
                    record
                        .validate()
                        .context("uncertain active cache pin root")?;
                    active.push(record);
                }
                Err(TryLockError::Error(error)) => {
                    return Err(error).context("qualify cache pin liveness");
                }
            }
        }
        // An interrupted admission can leave an unlocked sidecar without JSON.
        // A locked one without its record is unknown reachability, not absence.
        for (id, path) in leases {
            if records.contains(&id) {
                continue;
            }
            let lease = OpenOptions::new().read(true).write(true).open(&path)?;
            match lease.try_lock() {
                Ok(()) => {
                    drop(lease);
                    stale_orphan_leases.push(path);
                }
                Err(TryLockError::WouldBlock) => {
                    bail!("active cache pin lease has no reference record: {id}")
                }
                Err(TryLockError::Error(error)) => {
                    return Err(error).context("qualify orphan cache pin lease");
                }
            }
        }
        // Remove proved-inactive current-schema pins (.json before .lease so an
        // interrupted delete leaves only a cleanable orphan .lease) and orphan
        // leases only after the entire pin scan succeeds conservatively.
        for (pin_path, lease_path) in stale_v2_pins {
            safe_remove_cache_file(&cache_root, &pin_path)?;
            safe_remove_cache_file(&cache_root, &lease_path)?;
        }
        for lease_path in stale_orphan_leases {
            safe_remove_cache_file(&cache_root, &lease_path)?;
        }
        Ok(active)
    })
}
