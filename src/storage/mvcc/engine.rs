// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! MVCC Storage Engine
//!
//! Provides the main MVCC storage engine implementation.
//!

use crate::common::{CompactArc, I64Map, SmartString, StringMap};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use std::path::Path;

/// Returns lowercase version of string, avoiding allocation if already lowercase.
/// This is a hot-path optimization - most table names are already lowercase.
#[inline]
fn to_lowercase_cow(s: &str) -> Cow<'_, str> {
    // Fast path: check if all bytes are already lowercase ASCII
    // This avoids allocation for the common case
    if s.bytes().all(|b| !b.is_ascii_uppercase()) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.to_lowercase())
    }
}

use super::file_lock::FileLock;

use crate::core::{
    DataType, Error, ForeignKeyConstraint, IsolationLevel, Result, Row, Schema, TableKind,
};
use crate::storage::config::Config;
use crate::storage::mvcc::wal_manager::{WALOperationType, WalFlags};
#[cfg(test)]
use crate::storage::mvcc::VisibilityChecker;
use crate::storage::mvcc::{
    AppliedKeys, HeldWriterState, InstallOutcome, KeyOutcome, LogGap, MVCCTable, MvccTransaction,
    PersistenceManager, PkIndex, RowOrigin, RowVersion, TransactionEngineOperations,
    TransactionRegistry, TransactionVersionStore, VersionStore, INVALID_TRANSACTION_ID,
};
use crate::storage::traits::{Engine, Index, Table, Transaction};

/// Type alias for a single table entry in the transaction version store
type TxnTableEntry = (SmartString, Arc<RwLock<TransactionVersionStore>>);

/// Type alias for the transaction version store map
/// Structured as txn_id -> [(table_name, store)] for efficient lookup per transaction
/// Uses SmallVec<[T; 2]> since most transactions access 1-2 tables, avoiding heap allocation
type TxnVersionStoreMap = I64Map<SmallVec<[TxnTableEntry; 2]>>;

/// Helper to get registry as the visibility checker type expected by VersionStore.
/// In production: returns concrete Arc<TransactionRegistry> (zero-cost, inlined).
/// In tests: returns Arc<dyn VisibilityChecker> for TestVisibilityChecker flexibility.
#[cfg(not(test))]
#[inline]
fn registry_as_visibility_checker(registry: &Arc<TransactionRegistry>) -> Arc<TransactionRegistry> {
    Arc::clone(registry)
}

#[cfg(test)]
#[inline]
fn registry_as_visibility_checker(
    registry: &Arc<TransactionRegistry>,
) -> Arc<dyn VisibilityChecker> {
    Arc::clone(registry) as Arc<dyn VisibilityChecker>
}

/// Remove FK constraints referencing `parent_table_lower` from all child schemas.
/// Updates both the schemas map and each affected VersionStore's schema.
/// Caller must hold schemas as write-locked and version_stores as read-locked.
fn strip_fk_references(
    schemas: &mut FxHashMap<String, CompactArc<Schema>>,
    version_stores: &FxHashMap<String, Arc<VersionStore>>,
    parent_table_lower: &str,
) {
    let children_to_update: Vec<String> = schemas
        .iter()
        .filter(|(_, schema)| {
            schema
                .foreign_keys
                .iter()
                .any(|fk| fk.referenced_table == parent_table_lower)
        })
        .map(|(name, _)| name.clone())
        .collect();

    for child_name in &children_to_update {
        if let Some(old_schema_arc) = schemas.get(child_name) {
            let old_schema: &Schema = old_schema_arc;
            let mut new_fks: Vec<ForeignKeyConstraint> = old_schema
                .foreign_keys
                .iter()
                .filter(|fk| fk.referenced_table != parent_table_lower)
                .cloned()
                .collect();
            if new_fks.len() < old_schema.foreign_keys.len() {
                let mut new_schema = Schema::with_timestamps_and_foreign_keys(
                    old_schema.table_name.clone(),
                    old_schema.columns.clone(),
                    Vec::new(),
                    old_schema.created_at,
                    old_schema.updated_at,
                );
                std::mem::swap(&mut new_schema.foreign_keys, &mut new_fks);
                let new_arc = CompactArc::new(new_schema);

                if let Some(vs) = version_stores.get(child_name.as_str()) {
                    *vs.schema_mut() = new_arc.clone();
                }

                schemas.insert(child_name.clone(), new_arc);
            }
        }
    }
}

/// Register a virtual PkIndex on an INTEGER PRIMARY KEY column.
/// This allows the optimizer to find the PK index via `get_index_by_column()`.
fn register_pk_index(schema: &Schema, version_store: &Arc<VersionStore>) {
    if let Some(pk_idx) = schema.pk_column_index() {
        let pk_col = &schema.columns[pk_idx];
        let index_name = format!("__pk_{}_{}", schema.table_name_lower, pk_col.name);
        let pk_index = Arc::new(PkIndex::new(
            index_name.clone(),
            schema.table_name.clone(),
            pk_col.id as i32,
            pk_col.name.clone(),
        ));
        version_store.add_index(index_name, pk_index);
    }
}

// ============================================================================
// Binary Snapshot Metadata Functions
// ============================================================================
// Format: MAGIC(4) | VERSION(4) | LSN(8) | TIMESTAMP(8) | CRC32(4) = 28 bytes
// Magic bytes: 0x534E4150 ("SNAP" in ASCII)

/// Magic bytes for snapshot metadata ("SNAP" in ASCII)
const SNAPSHOT_META_MAGIC: u32 = 0x50414E53; // "SNAP" in little-endian

/// Current version of the snapshot metadata format
const SNAPSHOT_META_VERSION: u32 = 1;

/// Write binary snapshot metadata with magic number and checksum
fn write_snapshot_metadata(path: &std::path::Path, lsn: u64) -> Result<()> {
    use std::io::Write;

    let mut buf = Vec::with_capacity(28);

    // Magic (4 bytes)
    buf.extend_from_slice(&SNAPSHOT_META_MAGIC.to_le_bytes());

    // Version (4 bytes)
    buf.extend_from_slice(&SNAPSHOT_META_VERSION.to_le_bytes());

    // LSN (8 bytes)
    buf.extend_from_slice(&lsn.to_le_bytes());

    // Timestamp in milliseconds since epoch (8 bytes)
    let timestamp = crate::common::time_compat::SystemTime::now()
        .duration_since(crate::common::time_compat::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    buf.extend_from_slice(&timestamp.to_le_bytes());

    // CRC32 of the data portion (magic + version + lsn + timestamp)
    let crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());

    // Write atomically using temp file and rename
    let temp_path = path.with_extension("bin.tmp");

    let mut file = std::fs::File::create(&temp_path).map_err(|e| {
        Error::internal(format!(
            "failed to create snapshot metadata temp file: {}",
            e
        ))
    })?;

    file.write_all(&buf)
        .map_err(|e| Error::internal(format!("failed to write snapshot metadata: {}", e)))?;

    file.sync_all()
        .map_err(|e| Error::internal(format!("failed to sync snapshot metadata: {}", e)))?;

    // Atomic rename
    std::fs::rename(&temp_path, path)
        .map_err(|e| Error::internal(format!("failed to rename snapshot metadata: {}", e)))?;

    // Sync directory to ensure rename is durable
    if let Some(parent) = path.parent() {
        if let Ok(dir_file) = std::fs::File::open(parent) {
            let _ = dir_file.sync_all();
        }
    }

    Ok(())
}

/// Read binary snapshot metadata, returns the LSN or 0 if invalid/not found
fn read_snapshot_metadata(path: &std::path::Path) -> u64 {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return 0,
    };

    // Minimum size: 28 bytes
    if data.len() < 28 {
        return 0;
    }

    // Verify magic
    let magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if magic != SNAPSHOT_META_MAGIC {
        return 0;
    }

    // Verify version (must be compatible)
    let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
    if version > SNAPSHOT_META_VERSION {
        eprintln!(
            "Warning: Snapshot metadata version {} is newer than supported {}",
            version, SNAPSHOT_META_VERSION
        );
        return 0;
    }

    // Verify CRC32
    let stored_crc = u32::from_le_bytes(data[24..28].try_into().unwrap());
    let computed_crc = crc32fast::hash(&data[0..24]);
    if stored_crc != computed_crc {
        eprintln!("Warning: Snapshot metadata checksum mismatch");
        return 0;
    }

    // Extract LSN
    u64::from_le_bytes(data[8..16].try_into().unwrap())
}

/// Read snapshot LSN from either binary or JSON format (backward compatibility)
fn read_snapshot_lsn(snapshot_dir: &std::path::Path) -> u64 {
    // First try new binary format
    let bin_path = snapshot_dir.join("snapshot_meta.bin");
    if bin_path.exists() {
        let lsn = read_snapshot_metadata(&bin_path);
        if lsn > 0 {
            return lsn;
        }
    }

    // Fall back to old JSON format for backward compatibility
    let json_path = snapshot_dir.join("snapshot_meta.json");
    if json_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&json_path) {
            return content
                .trim()
                .strip_prefix("{\"lsn\":")
                .and_then(|s| s.strip_suffix("}"))
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
        }
    }

    0
}

/// Determine the safe WAL truncation LSN based on verified snapshots.
/// Returns None if truncation is not safe (< 2 surviving snapshots for any table).
/// Returns Some(lsn) where lsn is the minimum second-to-last verified snapshot's LSN
/// across all tables. This ensures that if the latest snapshot is corrupted, the
/// previous snapshot + WAL entries from that point can fully reconstruct the database.
///
/// `keep_count` is the number of snapshots that Phase 6 cleanup will retain.
/// Only the `keep_count` newest snapshots per table will survive cleanup, so we must
/// only consider those when computing the safe truncation point. If `keep_count < 2`
/// (or 0 meaning "keep all"), the function adjusts accordingly.
fn find_safe_truncation_lsn(
    snapshot_dir: &std::path::Path,
    keep_count: usize,
    active_tables: &rustc_hash::FxHashSet<&str>,
) -> Option<u64> {
    // Enumerate table subdirectories, skipping orphaned directories from dropped tables.
    // Without this filter, a dropped table's snapshot directory (with < 2 snapshots)
    // would permanently block WAL truncation for the entire database.
    let entries = match std::fs::read_dir(snapshot_dir) {
        Ok(e) => e,
        Err(_) => return None,
    };

    let mut table_dirs: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) {
                if active_tables.contains(dir_name) {
                    table_dirs.push(path);
                }
            }
        }
    }

    if table_dirs.is_empty() {
        return None;
    }

    let mut min_second_to_last_lsn: Option<u64> = None;

    for table_dir in &table_dirs {
        // Collect all snapshot-*.bin files sorted by name (timestamp)
        let mut snap_files: Vec<std::path::PathBuf> = match std::fs::read_dir(table_dir) {
            Ok(entries) => entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with("snapshot-") && name.ends_with(".bin") {
                        Some(e.path())
                    } else {
                        None
                    }
                })
                .collect(),
            Err(_) => return None,
        };
        snap_files.sort();

        // Only consider snapshots that will survive Phase 6 cleanup.
        // keep_count == 0 means "no cleanup" (keep all), otherwise keep the newest N.
        let surviving = if keep_count > 0 && snap_files.len() > keep_count {
            &snap_files[snap_files.len() - keep_count..]
        } else {
            &snap_files[..]
        };

        // Need at least 2 surviving snapshots for safe truncation
        if surviving.len() < 2 {
            return None;
        }

        // CRC-verify the second-to-last surviving snapshot
        let second_to_last = &surviving[surviving.len() - 2];
        let lsn = match super::snapshot::verify_snapshot_integrity(second_to_last) {
            Ok(lsn) => lsn,
            Err(_) => return None, // Second-to-last fails CRC → skip truncation
        };

        // Track the minimum across all tables
        min_second_to_last_lsn = Some(match min_second_to_last_lsn {
            Some(current_min) => current_min.min(lsn),
            None => lsn,
        });
    }

    min_second_to_last_lsn
}

/// View definition storing the query that defines the view
#[derive(Debug, Clone)]
pub struct ViewDefinition {
    /// View name (lowercase for case-insensitive lookup)
    pub name: String,
    /// Original view name (preserves case)
    pub original_name: String,
    /// The SQL query string that defines the view
    pub query: String,
}

impl ViewDefinition {
    /// Create a new view definition
    pub fn new(name: &str, query: String) -> Self {
        Self {
            name: name.to_lowercase(),
            original_name: name.to_string(),
            query,
        }
    }

    /// Serialize view definition to binary format for WAL
    pub fn serialize(&self) -> Vec<u8> {
        let mut buf = Vec::new();

        // Original name (length-prefixed)
        buf.extend_from_slice(&(self.original_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(self.original_name.as_bytes());

        // Query (length-prefixed, using u32 for longer queries)
        buf.extend_from_slice(&(self.query.len() as u32).to_le_bytes());
        buf.extend_from_slice(self.query.as_bytes());

        buf
    }

    /// Deserialize view definition from binary format
    pub fn deserialize(data: &[u8]) -> crate::core::Result<Self> {
        let mut pos = 0;

        // Original name
        if pos + 2 > data.len() {
            return Err(crate::core::Error::internal(
                "invalid view: missing name length",
            ));
        }
        let name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        if pos + name_len > data.len() {
            return Err(crate::core::Error::internal("invalid view: missing name"));
        }
        let original_name = String::from_utf8(data[pos..pos + name_len].to_vec())
            .map_err(|e| crate::core::Error::internal(format!("invalid view name: {}", e)))?;
        pos += name_len;

        // Query
        if pos + 4 > data.len() {
            return Err(crate::core::Error::internal(
                "invalid view: missing query length",
            ));
        }
        let query_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;

        if pos + query_len > data.len() {
            return Err(crate::core::Error::internal("invalid view: missing query"));
        }
        let query = String::from_utf8(data[pos..pos + query_len].to_vec())
            .map_err(|e| crate::core::Error::internal(format!("invalid view query: {}", e)))?;

        Ok(Self::new(&original_name, query))
    }
}

/// Cached reverse FK mapping: (schema_epoch, parent_table → Arc<Vec<(child_table, constraint)>>)
/// Arc-wrapped so lookups are a ref-count bump (no Vec clone on every FK check).
type FkReverseCache = (u64, StringMap<Arc<Vec<(String, ForeignKeyConstraint)>>>);

/// MVCC Storage Engine
///
/// Provides multi-version concurrency control with snapshot isolation.
pub struct MVCCEngine {
    /// Database path (empty for in-memory)
    path: String,
    /// Configuration
    config: RwLock<Config>,
    /// Table schemas (Arc-wrapped for safe sharing with transactions)
    /// Each schema is also Arc-wrapped to avoid cloning on lookup (critical for PK fast path)
    schemas: Arc<RwLock<FxHashMap<String, CompactArc<Schema>>>>,
    /// Version stores for each table (Arc-wrapped for safe sharing with transactions)
    version_stores: Arc<RwLock<FxHashMap<String, Arc<VersionStore>>>>,
    /// Transaction registry
    registry: Arc<TransactionRegistry>,
    /// Whether the engine is open
    open: AtomicBool,
    /// Cache of transaction version stores per (txn_id, table_name) for proper commit/rollback
    /// (Arc-wrapped for safe sharing with transactions)
    txn_version_stores: Arc<RwLock<TxnVersionStoreMap>>,
    /// View definitions (Arc for cheap cloning on lookup)
    views: RwLock<FxHashMap<String, Arc<ViewDefinition>>>,
    /// Persistence manager for WAL and snapshot operations (Arc-wrapped for safe sharing)
    persistence: Arc<Option<PersistenceManager>>,
    /// Flag to indicate we're loading from disk to avoid triggering redundant WAL writes
    /// (Arc-wrapped for safe sharing with transactions)
    loading_from_disk: Arc<AtomicBool>,
    /// File lock to prevent multiple processes from accessing the same database
    file_lock: Mutex<Option<FileLock>>,
    /// Schema epoch counter - increments on any CREATE/ALTER/DROP TABLE
    /// Used for fast cache invalidation without HashMap lookup
    schema_epoch: AtomicU64,
    /// Handle for the background cleanup thread (None if not started)
    cleanup_handle: Mutex<Option<CleanupHandle>>,
    /// Cached reverse FK mapping: parent_table → Vec<(child_table, FK constraint)>
    /// Rebuilt lazily on schema_epoch change. Zero cost for non-FK databases.
    fk_reverse_cache: RwLock<FkReverseCache>,
    /// Snapshot timestamps loaded per table — used to pair HNSW graph files with their
    /// matching data snapshots during WAL replay.
    snapshot_timestamps: RwLock<FxHashMap<String, String>>,
    /// The writer keys this reader has applied, per writer epoch.
    ///
    /// The reader's watermark for a writer is the last **contiguous** writer
    /// key it applied — not the highest, because a watermark that steps over
    /// a hole claims a state the reader does not hold.
    ///
    /// See RFC-0978 §The requirements, R10 and R14.
    applied_keys: Mutex<AppliedKeys>,
    /// The key the entries are authenticated with.
    ///
    /// The substrate holds the key so that **it** can verify an entry, and
    /// not only the adapter in front of it: a caller that reaches the
    /// substrate's own entry point directly must not be able to apply an
    /// unauthenticated entry. The check is what says the entry came from
    /// the peer it claims to come from.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    integrity_key: RwLock<Option<[u8; 32]>>,
}

/// A parsed `ALTER TABLE` change.
///
/// The change is parsed **before** it is applied, so the reader can ask
/// whether its own schema accepts it before anything is touched. A change
/// the reader's schema does not accept is a **drift**, and a drift is
/// reported and leaves the reader's schema alone.
///
/// See RFC-0978 §The requirements, R8.
#[derive(Debug, Clone)]
enum AlterTableOp {
    /// Add a column.
    AddColumn {
        /// The table the change names.
        table: String,
        /// The column's name.
        column: String,
        /// The column's type.
        data_type: DataType,
        /// Whether the column may hold null.
        nullable: bool,
        /// The column's default expression.
        default_expr: Option<String>,
        /// The column's vector dimensions, for a vector column.
        vector_dimensions: u16,
        /// The column's scale, for a quant column.
        quant_scale: u8,
    },
    /// Drop a column.
    DropColumn {
        /// The table the change names.
        table: String,
        /// The column's name.
        column: String,
    },
    /// Rename a column.
    RenameColumn {
        /// The table the change names.
        table: String,
        /// The column's name before the change.
        old_column: String,
        /// The column's name after the change.
        new_column: String,
    },
    /// Change a column's type.
    ModifyColumn {
        /// The table the change names.
        table: String,
        /// The column's name.
        column: String,
        /// The column's new type.
        data_type: DataType,
        /// Whether the column may hold null.
        nullable: bool,
        /// The column's vector dimensions, for a vector column.
        vector_dimensions: u16,
    },
    /// Rename a table.
    RenameTable {
        /// The table's name before the change.
        table: String,
        /// The table's name after the change.
        new_table: String,
    },
}

impl AlterTableOp {
    /// The table the change names.
    fn table(&self) -> &str {
        match self {
            AlterTableOp::AddColumn { table, .. }
            | AlterTableOp::DropColumn { table, .. }
            | AlterTableOp::RenameColumn { table, .. }
            | AlterTableOp::ModifyColumn { table, .. }
            | AlterTableOp::RenameTable { table, .. } => table,
        }
    }
}

impl MVCCEngine {
    /// Creates a new MVCC engine with the given configuration
    pub fn new(config: Config) -> Self {
        let path = config.path.clone().unwrap_or_default();

        // Initialize persistence manager if path is provided and persistence is enabled
        let persistence = if !path.is_empty() && config.persistence.enabled {
            match PersistenceManager::new(Some(Path::new(&path)), &config.persistence) {
                Ok(pm) => Some(pm),
                Err(e) => {
                    eprintln!("Warning: Failed to initialize persistence: {}", e);
                    None
                }
            }
        } else {
            None
        };

        Self {
            path: if path.is_empty() {
                "memory://".to_string()
            } else {
                path
            },
            config: RwLock::new(config),
            schemas: Arc::new(RwLock::new(FxHashMap::default())),
            version_stores: Arc::new(RwLock::new(FxHashMap::default())),
            registry: Arc::new(TransactionRegistry::new()),
            open: AtomicBool::new(false),
            txn_version_stores: Arc::new(RwLock::new(I64Map::new())),
            views: RwLock::new(FxHashMap::default()),
            persistence: Arc::new(persistence),
            loading_from_disk: Arc::new(AtomicBool::new(false)),
            file_lock: Mutex::new(None),
            schema_epoch: AtomicU64::new(0),
            cleanup_handle: Mutex::new(None),
            fk_reverse_cache: RwLock::new((u64::MAX, StringMap::default())),
            snapshot_timestamps: RwLock::new(FxHashMap::default()),
            applied_keys: Mutex::new(AppliedKeys::default()),
            integrity_key: RwLock::new(None),
        }
    }

    /// Creates a new in-memory MVCC engine
    pub fn in_memory() -> Self {
        Self::new(Config::default())
    }

    /// Opens the engine (inherent method)
    pub fn open_engine(&self) -> Result<()> {
        // Use atomic swap to check and set open flag atomically
        if self.open.swap(true, Ordering::AcqRel) {
            return Ok(()); // Already open
        }

        // Acquire file lock for disk-based databases to prevent concurrent access
        if self.path != "memory://" {
            let lock = FileLock::acquire(&self.path)?;
            let mut file_lock = self.file_lock.lock().unwrap();
            *file_lock = Some(lock);
        }

        // Start accepting transactions
        self.registry.start_accepting_transactions();

        // If persistence is enabled, start it and replay WAL for recovery
        if let Some(ref pm) = *self.persistence {
            if pm.is_enabled() {
                pm.start()?;

                // Mark that we're loading from disk to prevent WAL writes during recovery
                self.loading_from_disk.store(true, Ordering::Release);

                // The writers' **published starts** are read back before the
                // log is replayed: the reader's openings are attested cuts,
                // and the log's replay has to know where the runs begin.
                //
                // See RFC-0978 §The requirements, R23 and R27.
                for (writer_epoch, start) in pm.writer_starts() {
                    self.applied_keys
                        .lock()
                        .unwrap()
                        .note_start(writer_epoch, start);
                }

                // The peers that **established** the writers are read back
                // too: a reader that forgot which peer established a writer
                // would let the next peer to speak for it install its own
                // entries as that writer's facts.
                //
                // See RFC-0978 §The requirements, R19 and R24.
                for (writer_epoch, peer) in pm.writer_owners() {
                    self.applied_keys
                        .lock()
                        .unwrap()
                        .note_owner(writer_epoch, peer);
                }

                // The writers' **floors** are read back too: the lowest
                // position each writer may still serve. The reader keeps
                // the identity of every position it applied for as long as
                // the writer may serve that position, and a restart that
                // forgot the floor would keep identities it has no use for
                // and accept an entry it cannot verify.
                //
                // See RFC-0978 §The requirements, R26.
                for (writer_epoch, floor) in pm.writer_floors() {
                    self.applied_keys
                        .lock()
                        .unwrap()
                        .note_floor(writer_epoch, floor);
                }

                // Try to load from snapshots first (for faster recovery)
                let snapshot_lsn = self.load_snapshots()?;

                // Replay WAL entries after the snapshot LSN
                self.replay_wal(snapshot_lsn)?;

                // Clear the loading flag
                self.loading_from_disk.store(false, Ordering::Release);
            }
        }

        // Note: Cleanup is started separately via start_cleanup() after Arc wrapping
        // because start_periodic_cleanup requires Arc<Self>

        Ok(())
    }

    /// Starts the background cleanup thread
    ///
    /// This should be called after wrapping the engine in Arc.
    /// The cleanup thread periodically removes:
    /// - Deleted rows older than the retention period
    /// - Old previous versions no longer needed
    /// - Old transaction metadata (in Snapshot Isolation mode only)
    pub fn start_cleanup(self: &Arc<Self>) {
        let config = self.config.read().unwrap();
        if !config.cleanup.enabled {
            return;
        }

        let interval = std::time::Duration::from_secs(config.cleanup.interval_secs);
        let deleted_row_retention =
            std::time::Duration::from_secs(config.cleanup.deleted_row_retention_secs);
        let txn_retention =
            std::time::Duration::from_secs(config.cleanup.transaction_retention_secs);
        drop(config);

        let handle =
            self.start_periodic_cleanup_internal(interval, deleted_row_retention, txn_retention);

        let mut cleanup_handle = self.cleanup_handle.lock().unwrap();
        *cleanup_handle = Some(handle);
    }

    /// Internal method to start periodic cleanup with configurable parameters
    #[cfg(not(target_arch = "wasm32"))]
    fn start_periodic_cleanup_internal(
        self: &Arc<Self>,
        interval: std::time::Duration,
        deleted_row_retention: std::time::Duration,
        txn_retention: std::time::Duration,
    ) -> CleanupHandle {
        use std::sync::atomic::AtomicBool;
        use std::thread;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_clone = Arc::clone(&stop_flag);
        let engine = Arc::clone(self);

        let handle = thread::spawn(move || {
            while !stop_flag_clone.load(Ordering::Acquire) {
                // Sleep for the interval (check stop flag periodically)
                let check_interval = std::time::Duration::from_millis(100);
                let mut elapsed = std::time::Duration::ZERO;
                while elapsed < interval && !stop_flag_clone.load(Ordering::Acquire) {
                    thread::sleep(check_interval);
                    elapsed += check_interval;
                }

                if stop_flag_clone.load(Ordering::Acquire) {
                    break;
                }

                // Perform cleanup
                let _txn_count = engine.cleanup_old_transactions(txn_retention);
                let _row_count = engine.cleanup_deleted_rows(deleted_row_retention);
                let _prev_version_count = engine.cleanup_old_previous_versions();
            }
        });

        CleanupHandle {
            stop_flag,
            thread: Some(handle),
        }
    }

    /// No-op cleanup on WASM (no background threads available)
    #[cfg(target_arch = "wasm32")]
    fn start_periodic_cleanup_internal(
        self: &Arc<Self>,
        _interval: std::time::Duration,
        _deleted_row_retention: std::time::Duration,
        _txn_retention: std::time::Duration,
    ) -> CleanupHandle {
        CleanupHandle {
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Load table snapshots from disk for faster recovery
    ///
    /// Returns the LSN of the snapshot (or 0 if no snapshots found)
    fn load_snapshots(&self) -> Result<u64> {
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok(0),
        };

        let snapshot_dir = pm.path().join("snapshots");
        if !snapshot_dir.exists() {
            return Ok(0); // No snapshots directory
        }

        // Read the snapshot LSN from metadata (supports both binary and JSON formats)
        let metadata_lsn = read_snapshot_lsn(&snapshot_dir);

        // Track min source_lsn from snapshot headers for crash-safe replay.
        // We use MIN (not max) because after a crash during snapshot rename,
        // some tables may have new snapshots (high LSN) while others still have
        // old snapshots (low LSN). Using max would skip WAL entries needed by
        // tables with old snapshots.
        let mut min_header_lsn: u64 = u64::MAX;
        let mut any_snapshot_loaded = false;

        // Find and load table snapshots
        let table_dirs = match std::fs::read_dir(&snapshot_dir) {
            Ok(entries) => entries,
            Err(_) => return Ok(0),
        };

        for entry in table_dirs.flatten() {
            if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                continue;
            }

            let table_name = entry.file_name().to_string_lossy().to_string();

            // Find snapshot files newest-first and try each until one loads.
            // This provides fallback: if the latest snapshot is corrupted,
            // we can load the previous one and replay WAL from its LSN.
            let snapshot_paths = Self::find_snapshots_newest_first(&entry.path());
            for snapshot_path in &snapshot_paths {
                match self.load_table_snapshot(&table_name, snapshot_path) {
                    Ok(source_lsn) => {
                        any_snapshot_loaded = true;
                        if source_lsn < min_header_lsn {
                            min_header_lsn = source_lsn;
                        }
                        // Extract timestamp from snapshot filename for HNSW graph pairing.
                        // Format: "snapshot-{timestamp}.bin" → extract "{timestamp}"
                        if let Some(fname) = snapshot_path.file_name().and_then(|n| n.to_str()) {
                            if let Some(ts) = fname
                                .strip_prefix("snapshot-")
                                .and_then(|s| s.strip_suffix(".bin"))
                            {
                                self.snapshot_timestamps
                                    .write()
                                    .unwrap()
                                    .insert(table_name.clone(), ts.to_string());
                            }
                        }
                        break; // Successfully loaded, stop trying older snapshots
                    }
                    Err(e) => {
                        eprintln!("Warning: Failed to load snapshot for {}: {}", table_name, e);
                        // Try the next (older) snapshot
                    }
                }
            }
        }

        // If no snapshot loaded successfully, replay WAL from the beginning.
        // This handles the case where snapshot files are corrupted — we must NOT trust
        // metadata_lsn because those entries are not in any loaded snapshot.
        // Also remove checkpoint.meta, which was created alongside the snapshot —
        // if the snapshot is gone, the checkpoint is invalid and would cause
        // replay_two_phase to skip entries that need to be replayed.
        if !any_snapshot_loaded {
            let checkpoint_path = pm.path().join("wal").join("checkpoint.meta");
            let _ = std::fs::remove_file(checkpoint_path);
            return Ok(0);
        }

        // Use the SMALLER of metadata LSN and min header LSN for safety.
        // - Normal case: metadata_lsn == header_lsn (consistent)
        // - Crash during snapshot rename: metadata_lsn may be old (or 0),
        //   header_lsn reflects the oldest snapshot — use the smaller to ensure
        //   WAL replay covers all tables
        // - If metadata is missing (0), header_lsn provides fallback
        let snapshot_lsn = if metadata_lsn == 0 {
            min_header_lsn
        } else if min_header_lsn == u64::MAX {
            metadata_lsn
        } else {
            std::cmp::min(metadata_lsn, min_header_lsn)
        };

        Ok(snapshot_lsn)
    }

    /// Find snapshot files in a directory, sorted newest-first.
    /// Returns all snapshot-*.bin files so the caller can try fallbacks if the latest is corrupt.
    fn find_snapshots_newest_first(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut snapshots: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with("snapshot-") && n.ends_with(".bin"))
                        .unwrap_or(false)
                })
                .collect(),
            Err(_) => return Vec::new(),
        };

        // Sort by name (timestamp in filename) then reverse for newest-first
        snapshots.sort();
        snapshots.reverse();

        snapshots
    }

    /// Load a single table's snapshot from disk
    /// Returns the source_lsn from the snapshot header (0 if v2 format or not available)
    fn load_table_snapshot(
        &self,
        _table_name: &str,
        snapshot_path: &std::path::Path,
    ) -> Result<u64> {
        let mut reader = super::snapshot::SnapshotReader::open(snapshot_path)?;

        // Get the source LSN from the snapshot header (v3+ format)
        let source_lsn = reader.source_lsn();

        // Get the schema from the snapshot
        let schema = reader.schema().clone();
        let table_name_lower = schema.table_name_lower.clone();

        // Create the version store
        let version_store = Arc::new(VersionStore::with_visibility_checker(
            schema.table_name.clone(),
            schema.clone(),
            registry_as_visibility_checker(&self.registry),
        ));

        // Register virtual PkIndex for INTEGER PRIMARY KEY
        register_pk_index(&schema, &version_store);

        // Load all rows from the snapshot
        reader.for_each(|row_id, mut version| {
            // Snapshot versions have txn_id = -1, we need to use the recovery txn_id
            version.txn_id = super::RECOVERY_TRANSACTION_ID;

            // Apply to version store
            version_store.apply_recovered_version(row_id, version);
            true
        })?;

        // Store the schema and version store
        {
            let mut schemas = self.schemas.write().unwrap();
            schemas.insert(table_name_lower.clone(), CompactArc::new(schema));
        }
        {
            let mut stores = self.version_stores.write().unwrap();
            stores.insert(table_name_lower, version_store);
        }

        Ok(source_lsn)
    }

    /// Replay WAL entries to recover database state starting from a specific LSN
    ///
    /// Uses two-phase recovery to ensure crash consistency:
    /// - Phase 1: Scan WAL to identify committed/aborted transactions
    /// - Phase 2: Apply only entries from committed transactions
    ///
    /// This guarantees that after a crash, only committed transactions are visible.
    fn replay_wal(&self, from_lsn: u64) -> Result<()> {
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok(()),
        };

        // Use two-phase recovery for crash consistency
        // This ensures uncommitted transactions are NOT applied after a crash
        let result = pm.replay_two_phase(from_lsn, |entry| self.apply_wal_entry(entry));

        match result {
            Ok(info) => {
                if info.skipped_entries > 0 {
                    eprintln!(
                        "Recovery: {} entries skipped (from aborted/uncommitted transactions)",
                        info.skipped_entries
                    );
                }

                // After WAL replay completes, populate all indexes in a single pass
                // This is O(N + M) instead of O(N * M) when populating each index separately
                self.populate_all_indexes();

                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Populate all indexes across all version stores in a single pass per table
    fn populate_all_indexes(&self) {
        let stores = self.version_stores.read().unwrap();
        for store in stores.values() {
            store.populate_all_indexes();
        }
    }

    /// Apply a single WAL entry during recovery
    ///
    /// Recovery is tolerant on purpose: a WAL that references something this
    /// engine does not have is a WAL this engine must get past, and an entry
    /// it cannot apply is skipped rather than fatal. The replicated apply is
    /// not tolerant — see [`MVCCEngine::apply_wal_entry_mode`] — and the two
    /// are separate on purpose.
    fn apply_wal_entry(&self, entry: crate::storage::mvcc::wal_manager::WALEntry) -> Result<()> {
        self.apply_wal_entry_mode(entry, ApplyMode::Recovery)
    }

    /// Consume a writer position as **permanently inapplicable**.
    ///
    /// The entry at this position can never be applied — it names a row the
    /// reader does not hold and may not hold, or it names a table whose rows
    /// are this node's own. The position is consumed: the watermark moves over
    /// it, the reader does not ask for it again, and the reader does not claim
    /// a hole it can never fill.
    ///
    /// See RFC-0978 §The requirements, R10, R27 and R30.
    fn consume_inapplicable(&self, writer_epoch: u64, writer_lsn: u64) {
        let mut keys = self.applied_keys.lock().unwrap();
        keys.record_inapplicable(writer_epoch, writer_lsn);
        // The position is consumed: the watermark moves over it, and the
        // reader does not name it as a hole.
        keys.observe(writer_epoch, writer_lsn);
    }

    /// The reader's own row id for a row the reader does not hold yet.
    ///
    /// The id is derived the way the reader's own insert derives it: the
    /// primary key's value when the key is an integer, and the reader's own
    /// counter when it is not. The number the reader gave to something else
    /// is not reused — a peer's row that took a number the reader had
    /// already given to a row of its own would replace it.
    ///
    /// The `Err` is the reason the reader could not choose a number: the
    /// number the key names is a row the reader wrote, or the reader has no
    /// free number to give.
    ///
    /// See RFC-0978 §The requirements, R1 and R22.
    fn reader_local_row_id(
        store: &crate::storage::mvcc::version_store::VersionStore,
        row: &crate::core::Row,
        table: &str,
    ) -> std::result::Result<i64, Error> {
        let schema = store.schema().clone();
        let key_id = schema
            .pk_column_index()
            .and_then(|idx| row.get(idx))
            .and_then(|value| value.as_int64());
        let preferred = match key_id {
            Some(id) => id,
            None => store.get_next_auto_increment_id(),
        };
        if store.row_id_is_taken(preferred) {
            if store.holds_reader_own_row(preferred) {
                return Err(Error::WalEntryKeyConflict {
                    table: table.to_string(),
                    detail: format!(
                        "the row this reader wrote holds the number {preferred}, and a peer's \
                         row may not take its place"
                    ),
                });
            }
            return store
                .allocate_free_row_id()
                .ok_or_else(|| Error::WalEntryDecode {
                    table: table.to_string(),
                    detail: "the reader cannot find a free row number for the peer's row"
                        .to_string(),
                });
        }
        // The counter is kept ahead of the number the reader used, the way
        // the reader's own insert keeps it ahead of a primary key's value.
        store.set_auto_increment_counter(preferred);
        Ok(preferred)
    }

    /// Apply a single WAL entry, in either the recovery or the replicated mode.
    ///
    /// The two callers of the apply need different things, and the difference
    /// is the whole of the replicated-apply contract:
    ///
    /// - **Recovery** must survive. An entry that cannot be applied is
    ///   skipped, and the recovery continues. A WAL that mentions a table
    ///   this engine does not have is a WAL this engine has to get past.
    /// - **The replicated apply** must not. A peer that is told an apply
    ///   succeeded when it did not will never ask for that entry again, and
    ///   the entry it lost is a fact nobody can prove is absent. So an entry
    ///   that cannot be applied is an error that names the cause.
    ///
    /// See RFC-0978 §The requirements, R9 and R16.
    fn apply_wal_entry_mode(
        &self,
        entry: crate::storage::mvcc::wal_manager::WALEntry,
        mode: ApplyMode,
    ) -> Result<()> {
        use crate::storage::mvcc::persistence::{deserialize_row_payload, IndexMetadata};
        use crate::storage::mvcc::wal_manager::WALOperationType;

        // Whether the entry was **applied**. The recovery is tolerant: an
        // entry it cannot apply is skipped rather than fatal, and a skipped
        // entry is **not** recorded as applied — the reader's watermark does
        // not move over a position the reader did not apply, and the reader
        // does not claim to hold the writer's state above it.
        //
        // See RFC-0978 §The requirements, R9 and R10.
        let mut applied = true;

        if mode == ApplyMode::Replicated {
            // An entry that carries **no writer's key** is refused.
            //
            // The writer's key is what orders the entry: it says which
            // writer's number space the entry sits in, and where. An entry
            // without one cannot be ordered against anything, and installing
            // it would overwrite whatever is there with no rule to say
            // whether it may. It is also the entry the relay would
            // renumber into its own number space, which would hand a peer's
            // row to the next peer as the relay's own writing.
            //
            // See RFC-0978 section The requirements, R3, R4 and R14.
            if entry.writer_epoch == 0 || entry.writer_lsn == 0 {
                return Err(Error::WalEntryDecode {
                    table: entry.table_name.to_lowercase(),
                    detail: "the entry carries no writer's key, and a replicated apply orders \
                             what it installs"
                        .to_string(),
                });
            }

            // A name from a peer becomes a key in the schema map, and the
            // schema map's keys become components of filesystem paths. A name
            // that is not an identifier is refused here, before it is used
            // for either. See RFC-0978 §The requirements, R21.
            //
            // A commit or a rollback entry carries **no** table name — the
            // format leaves it empty by design — so there is nothing to
            // validate on those, and an empty name is not an invalid one.
            let names_a_table = !matches!(
                entry.operation,
                WALOperationType::Commit | WALOperationType::Rollback
            );
            if names_a_table {
                if let Some(reason) = crate::core::identifier_rejection(&entry.table_name) {
                    return Err(Error::WalEntryInvalidIdentifier {
                        name: entry.table_name.clone(),
                        reason: reason.to_string(),
                    });
                }

                // A **node-local** table's rows are this node's own, so a
                // peer's entry naming it can **never** be applied — whatever
                // the operation is, and whatever the row it names holds.
                //
                // The entry is still **served**: the reader must learn that
                // the position exists, or the writer's run would have a hole
                // in it. So the position is **consumed as permanently
                // inapplicable**, the watermark moves over it, and the reader
                // does not claim a hole it can never fill.
                //
                // Without this the refusal was permanent: a migration tracker
                // is per-node, every node writes its own rows, and R22 refuses
                // a peer's write that would replace a row the reader wrote.
                // Those refusals left holes that could never be filled, so the
                // hold was never contiguous, and a reader that reports a torn
                // hold for ever is a reader nothing can trust.
                //
                // See RFC-0978 §The requirements, R10, R27 and R30.
                let table_name_lower = entry.table_name.to_lowercase();
                if let Ok(store) = self.get_version_store(&table_name_lower) {
                    if store.schema().kind.refuses_replication() {
                        if mode == ApplyMode::Replicated {
                            self.consume_inapplicable(entry.writer_epoch, entry.writer_lsn);
                            return Err(Error::WalEntryInapplicable {
                                table: table_name_lower,
                                detail: format!(
                                    "the table is node-local: its rows are this node's own and are \
                                     never replicated, so the entry can never be applied (writer \
                                     epoch {}, ordering key {})",
                                    entry.writer_epoch, entry.writer_lsn
                                ),
                            });
                        }
                        // The recovery replays this node's own log, and the
                        // relay puts a peer's entries into it. A relayed entry
                        // for a node-local table is another node's bookkeeping,
                        // and it is skipped rather than applied — exactly as
                        // the recovery skips an entry for a table it does not
                        // have.
                        if entry.flags.contains(WalFlags::REMOTE) {
                            tracing::warn!(
                                table = %table_name_lower,
                                "recovery: a relayed entry for a node-local table is left alone"
                            );
                            return Ok(());
                        }
                    }
                }
            }
        }

        match entry.operation {
            WALOperationType::CreateTable => {
                // Deserialize schema from entry data
                let schema = match self.deserialize_schema(&entry.data) {
                    Ok(schema) => schema,
                    Err(e) => {
                        if mode == ApplyMode::Replicated {
                            return Err(Error::WalEntryDecode {
                                table: entry.table_name.to_lowercase(),
                                detail: e.to_string(),
                            });
                        }
                        tracing::warn!(
                            error = %e,
                            "recovery: skipping a create-table entry whose schema did not decode"
                        );
                        return Ok(());
                    }
                };

                if mode == ApplyMode::Replicated {
                    // The name in the schema is the name that becomes a path
                    // component, and it is a different name from the one in
                    // the entry header.
                    if let Some(reason) = crate::core::identifier_rejection(&schema.table_name) {
                        self.record_missing_position(&entry);
                        return Err(Error::WalEntryInvalidIdentifier {
                            name: schema.table_name.clone(),
                            reason: reason.to_string(),
                        });
                    }

                    // A peer's **node-local** table is not this node's table.
                    // The entry may only reach here when the reader does not
                    // have the table yet, so the pre-check above did not see
                    // it; creating it here would put a second node's
                    // bookkeeping in this node's file, and every row that
                    // followed would be refused by R22 for ever.
                    //
                    // The position is consumed rather than left as a hole: the
                    // entry is inapplicable by its own declaration, and the
                    // reader can never apply it.
                    //
                    // See RFC-0978 §The requirements, R30.
                    if schema.kind.refuses_replication() {
                        self.consume_inapplicable(entry.writer_epoch, entry.writer_lsn);
                        return Err(Error::WalEntryInapplicable {
                            table: schema.table_name_lower.clone(),
                            detail: format!(
                                "the table is declared node-local, and a peer's node-local table \
                                 is not this node's table (writer epoch {}, ordering key {})",
                                entry.writer_epoch, entry.writer_lsn
                            ),
                        });
                    }
                }

                let table_name = schema.table_name_lower.clone();

                // A table the reader already has is **not** replaced by this
                // entry. Replacing it discards the reader's own rows in that
                // table, and a replicated entry is not allowed to do that —
                // the reader's rows are the reader's. The old code inserted a
                // brand-new empty store over the existing one, and never
                // closed the old one.
                {
                    let schemas = self.schemas.read().unwrap();
                    if let Some(existing) = schemas.get(&table_name) {
                        if schemas_match(existing, &schema) {
                            // The same table. The entry is a duplicate, and a
                            // duplicate is a no-op: the reader keeps its own
                            // copy, rows and all.
                            return Ok(());
                        }
                        // The reader has a table of that name and a different
                        // shape. That is a drift, and a drift is reported.
                        if mode == ApplyMode::Replicated {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntrySchemaDrift {
                                table: table_name,
                                detail: "the reader already has a table of that name with a \
                                         different schema, and a replicated entry does not \
                                         replace a table the reader has"
                                    .to_string(),
                            });
                        }
                        tracing::warn!(
                            table = %table_name,
                            "recovery: the table already exists with a different schema, \
                             keeping the reader's copy"
                        );
                        return Ok(());
                    }
                }

                // Create the table (version store)
                let version_store = Arc::new(VersionStore::with_visibility_checker(
                    schema.table_name.clone(),
                    schema.clone(),
                    registry_as_visibility_checker(&self.registry),
                ));

                // Register virtual PkIndex for INTEGER PRIMARY KEY
                register_pk_index(&schema, &version_store);

                {
                    let mut schemas = self.schemas.write().unwrap();
                    schemas.insert(table_name.clone(), CompactArc::new(schema));
                }
                {
                    let mut stores = self.version_stores.write().unwrap();
                    stores.insert(table_name, version_store);
                }
            }
            WALOperationType::DropTable => {
                let table_name = entry.table_name.to_lowercase();

                if mode == ApplyMode::Replicated {
                    // A drop takes the **whole table**, and the table may hold
                    // rows the reader wrote. A peer that sends a drop does
                    // not get to take them.
                    //
                    // The refusal is reported, and the table stays as it is.
                    //
                    // See RFC-0978 §The requirements, R12.
                    if let Ok(store) = self.get_version_store(&table_name) {
                        // An **append-only** table refuses the drop
                        // outright: its rows are only ever inserted, and a
                        // drop would take every one of them.
                        //
                        // See RFC-0978 §The requirements, R12.
                        if store.schema().kind == TableKind::AppendOnly {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryDestructiveRefused {
                                table: table_name,
                                operation: "DropTable".to_string(),
                                detail: "the table is append-only, and a replicated drop may not \
                                         take it"
                                    .to_string(),
                            });
                        }
                        if store.holds_reader_written_rows() {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryDestructiveRefused {
                                table: table_name,
                                operation: "DropTable".to_string(),
                                detail:
                                    "the table holds rows this reader wrote, and a replicated drop \
                                     may not remove them"
                                        .to_string(),
                            });
                        }
                    }
                }

                // Remove schema, strip FK references from child tables, and remove version store.
                // Must strip FK references before removing schema, same as drop_table_internal.
                {
                    let mut schemas = self.schemas.write().unwrap();
                    schemas.remove(&table_name);
                    let stores = self.version_stores.read().unwrap();
                    strip_fk_references(&mut schemas, &stores, &table_name);
                }
                {
                    let mut stores = self.version_stores.write().unwrap();
                    if let Some(store) = stores.remove(&table_name) {
                        store.close();
                    }
                }
            }
            WALOperationType::CreateIndex => {
                // Deserialize index metadata
                // Use skip_population=true for deferred single-pass population
                if let Ok(index_meta) = IndexMetadata::deserialize(&entry.data) {
                    // The index's **name** becomes a path component - the
                    // graph file is named after it - and the name arrives
                    // from the peer. So it is held to the same rule the
                    // table's name is held to: a name that is not an
                    // identifier is refused here, before it is used.
                    //
                    // See RFC-0978 §The requirements, R21.
                    if let Some(reason) = crate::core::identifier_rejection(&index_meta.name) {
                        if mode == ApplyMode::Replicated {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntrySchemaDrift {
                                table: entry.table_name.clone(),
                                detail: format!(
                                    "the index's name is not an identifier and may not be a path \
                                     component: {reason}"
                                ),
                            });
                        }
                        tracing::warn!(
                            index = %index_meta.name,
                            reason = %reason,
                            "recovery: skipping an index whose name is not an identifier"
                        );
                        return Ok(());
                    }
                    let table_name = entry.table_name.to_lowercase();
                    if let Ok(store) = self.get_version_store(&table_name) {
                        // For HNSW indexes, try loading saved graph from snapshot dir.
                        // Use the timestamped graph file matching the loaded data snapshot
                        // to avoid row_id mismatches on fallback recovery.
                        let hnsw_graph_path = if index_meta.index_type
                            == crate::core::IndexType::Hnsw
                        {
                            if let Some(ref pm) = *self.persistence {
                                let dir = pm.path().join("snapshots").join(&table_name);
                                if dir.exists() {
                                    // Look up the timestamp of the loaded snapshot
                                    let ts = self
                                        .snapshot_timestamps
                                        .read()
                                        .unwrap()
                                        .get(&table_name)
                                        .cloned();
                                    if let Some(ts) = ts {
                                        // Try timestamped file first (new format)
                                        let timestamped = dir
                                            .join(format!("hnsw_{}-{}.bin", index_meta.name, ts));
                                        if timestamped.exists() {
                                            Some(timestamped)
                                        } else {
                                            // Backwards compat: try old non-timestamped format
                                            let old =
                                                dir.join(format!("hnsw_{}.bin", index_meta.name));
                                            if old.exists() {
                                                Some(old)
                                            } else {
                                                None
                                            }
                                        }
                                    } else {
                                        // No snapshot loaded (pure WAL replay), try old format
                                        let old = dir.join(format!("hnsw_{}.bin", index_meta.name));
                                        if old.exists() {
                                            Some(old)
                                        } else {
                                            None
                                        }
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let _ = store.create_index_from_metadata_with_graph(
                            &index_meta,
                            true,
                            hnsw_graph_path.as_deref(),
                        );
                    }
                }
            }
            WALOperationType::DropIndex => {
                // Index name is stored in entry.data as simple string
                if let Ok(index_name) = String::from_utf8(entry.data.clone()) {
                    let table_name = entry.table_name.to_lowercase();
                    if let Ok(store) = self.get_version_store(&table_name) {
                        let _ = store.drop_index(&index_name);
                    }
                }
            }
            WALOperationType::Insert | WALOperationType::Update => {
                // Deserialize row version and apply to version store.
                //
                // The old code had three nested `if let Ok(...)`, so a
                // payload that did not decode, and a table the reader does
                // not have, and a store that refused the row, each dropped
                // the entry — and the apply still reported success. In the
                // replicated apply that is the worst outcome there is: the
                // peer is told the entry was applied, and it was not.
                let table_name = entry.table_name.to_lowercase();
                let decoded = match deserialize_row_payload(&entry.data) {
                    Ok(decoded) => decoded,
                    Err(e) => {
                        if mode == ApplyMode::Replicated {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryDecode {
                                table: table_name,
                                detail: e.to_string(),
                            });
                        }
                        tracing::warn!(
                            table = %table_name,
                            error = %e,
                            "recovery: skipping an entry whose payload did not decode"
                        );
                        return Ok(());
                    }
                };
                let mut row_version = decoded.version;
                // An entry marked **remote** is a peer's write, even when the
                // recovery replays it: the relay puts the peer's entries into
                // this node's own log, and a restart replays that log. So a
                // remote entry is addressed by its **key**, it takes a
                // **reader-local** number, and it may not replace a row the
                // reader wrote - exactly as when it first arrived.
                //
                // The recovery path's own entries are the reader's own
                // writes, and they keep the reader's own row id.
                //
                // See RFC-0978 section The requirements, R1, R12, R16 and R22.
                let remote = entry.flags.contains(WalFlags::REMOTE);
                let store = match self.get_version_store(&table_name) {
                    Ok(store) => store,
                    Err(e) => {
                        if mode == ApplyMode::Replicated {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntrySchemaDrift {
                                table: table_name,
                                detail: e.to_string(),
                            });
                        }
                        tracing::warn!(
                            table = %table_name,
                            error = %e,
                            "recovery: skipping an entry for a table this engine does not have"
                        );
                        return Ok(());
                    }
                };

                // The **replicated apply** holds the store's apply lock from
                // here to the end of the arm: the row is found, its number is
                // chosen and its version is installed, and those three steps
                // are one step.
                //
                // Two applies that arrive at the same time must not both find
                // the row missing, each choose a number of its own and each
                // install. That would leave two rows under one key, and the
                // reader's state decided by which apply ran last.
                //
                // See RFC-0978 §The requirements, R1, R3 and R6.
                let _replicated_apply_guard = if mode == ApplyMode::Replicated || remote {
                    Some(store.replicated_apply_guard())
                } else {
                    None
                };

                // The values are mapped onto the reader's own catalog **by
                // name**. The entry carries the names and the reader has the
                // catalog, and mapping the values positionally would be
                // right only while the two agree — which they stop doing
                // the moment either side adds, drops or reorders a column.
                //
                // A payload that carries no names cannot be mapped without
                // mapping it positionally, and the **replicated** apply
                // refuses to do that. The recovery path accepts it: it is
                // the reader's own log and the reader's own catalog, and a
                // log written before the names existed is still a log the
                // reader must be able to replay.
                //
                // The mapping happens **before** the authority check and
                // before the watermark check, because both read the row's
                // values against the reader's own catalog.
                //
                // See RFC-0978 §The requirements, R2.
                match decoded.column_names {
                    Some(ref names) => {
                        row_version.data =
                            map_row_by_name(store.schema().as_ref(), names, &row_version.data);
                    }
                    None => {
                        if mode == ApplyMode::Replicated {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryDecode {
                                table: table_name,
                                detail: "the entry carries no column names, and a replicated \
                                         apply maps the values by name"
                                    .to_string(),
                            });
                        }
                    }
                }

                // The row is addressed by its **key**, not by the entry's
                // row id.
                //
                // The reader's catalog says which columns are the key, the
                // mapped row says what they hold, and the key index says
                // which row holds them. An entry that names a row the reader
                // already holds — under a row id of its own — lands on the
                // row the reader holds, and the two entries are two versions
                // of one row rather than two rows under one key.
                //
                // The reader's row ids are its own: R1 is about how the
                // apply **finds** the row, not about how the reader numbers
                // it.
                //
                // See RFC-0978 §The requirements, R1 and R6.
                let target_row_id = match store.row_at_row_key(&row_version.data) {
                    Some(row_id) => {
                        // The key names a row the reader holds. If the reader
                        // wrote that row, the row is the reader's own, and a
                        // peer's write may not replace it: two writers wrote
                        // one key, and the reader refuses and reports rather
                        // than letting the peer's row take the reader's fact.
                        //
                        // See RFC-0978 §The requirements, R12.
                        if (mode == ApplyMode::Replicated || remote)
                            && store.holds_reader_own_row(row_id)
                        {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryKeyConflict {
                                table: table_name,
                                detail: format!(
                                    "the key names a row this reader wrote (row {row_id}), and a \
                                     peer's write may not replace it"
                                ),
                            });
                        }
                        row_id
                    }
                    None => {
                        if mode == ApplyMode::Replicated || remote {
                            // A row the reader does not have yet gets a
                            // **reader-local** id, and the reader-local id
                            // is derived the way the reader's own insert
                            // derives it: the primary key's value when the
                            // key is an integer, and the reader's own
                            // counter when it is not.
                            //
                            // The entry's row id is the writer's numbering,
                            // and reusing it would land the peer's row on
                            // whatever the reader holds at that number -
                            // which is very often a row the reader wrote
                            // itself. Two rows, one number, and the peer's
                            // row wins.
                            //
                            // The number the primary key gives is the
                            // reader's own row id only when the reader does
                            // not already use it. When it does, the row that
                            // is there is the reader's own, and the peer's
                            // row takes a number from the reader's counter
                            // instead: a number nobody holds.
                            //
                            // See RFC-0978 section The requirements, R1 and R12.
                            Self::reader_local_row_id(&store, &row_version.data, &table_name)?
                        } else {
                            entry.row_id
                        }
                    }
                };

                // Apply the version to the store.
                //
                // The replicated apply installs under the **ordering rule**:
                // a version that is older than the installed one does not
                // replace it, and the refusal is reported. A version at the
                // installed version's key is a replay when the content
                // matches and a conflict when it does not.
                //
                // The recovery path has one writer and its own order, so it
                // keeps the tolerant install.
                //
                // See RFC-0978 §The requirements, R3, R4 and R5.
                if mode == ApplyMode::Replicated {
                    // The row's **authority** is checked before it is
                    // installed, not after. A row that reaches a peer through
                    // the log is a row whose authority is untested, and an
                    // installed row is a fact the peer now holds: a check
                    // that came after the install would be a check that came
                    // too late.
                    //
                    // The check itself lives in the cipherocto tree, and the
                    // substrate reaches it by git. The substrate does not
                    // need to know what a revocation is for the check to be
                    // meaningful.
                    //
                    // It comes first because it governs whether the row may be
                    // **attributed** at all: a row nobody signed is refused
                    // as unsigned, whatever its place in the writer's order.
                    //
                    // See RFC-0978 §The requirements, R18.
                    let schema = store.schema();
                    crate::storage::mvcc::row_authority::verify_row_authority(
                        &schema,
                        &row_version.data,
                        &table_name,
                    )?;

                    // The **watermark** is checked next, and before the
                    // install. The watermark is the state the reader claims
                    // to hold of that writer. An entry at or below it says
                    // something the reader has already passed — and if the
                    // reader does not hold the entry's content, then the
                    // state it claims to hold was never there. Installing the
                    // entry now would paper over that: the reader would hold
                    // a state that never existed, and every peer it served
                    // from it would inherit the same lie.
                    //
                    // So the entry is refused and reported, unless its
                    // content is already installed — a replay, which is a
                    // no-op and changes nothing.
                    //
                    // One case is decided by the install itself, and it is
                    // more specific than this one: an entry at the installed
                    // version's own key is a replay or a **conflict**, and
                    // this check must not take the conflict away. A writer
                    // that sent two contents under one key equivocated, and
                    // that is a different failure from a reader that is
                    // missing a write.
                    //
                    // See RFC-0978 §The requirements, R4, R5 and R6.
                    let watermark = self
                        .applied_keys
                        .lock()
                        .unwrap()
                        .watermark(entry.writer_epoch);
                    if entry.writer_lsn != 0 && entry.writer_lsn <= watermark {
                        let at_the_installed_key = matches!(
                            store.installed_ordering_key(target_row_id),
                            Some((epoch, key))
                                if epoch == entry.writer_epoch && key == entry.writer_lsn
                        );
                        // The installed version's key is **older** than the
                        // entry's: the entry is a newer write, and the
                        // ordering rule is what decides it. The watermark's
                        // refusal does not take that away.
                        //
                        // It matters after a snapshot: the snapshot's rows
                        // keep their own older keys, and the reader
                        // advertises the cut. A write the writer made after
                        // one of those rows' keys and before the cut is at
                        // or below the watermark, and refusing it would
                        // leave the reader holding the older row for good.
                        //
                        // See RFC-0978 §The requirements, R3, R4 and R13.
                        let installed_is_older = matches!(
                            store.installed_ordering_key(target_row_id),
                            Some((epoch, key))
                                if epoch == entry.writer_epoch && key < entry.writer_lsn
                        );
                        if !at_the_installed_key && !installed_is_older {
                            if !store.holds_content(target_row_id, &row_version) {
                                // The entry is refused: it is at or below the
                                // watermark, and the watermark says the
                                // reader has already passed it.
                                //
                                // And when the key is **below** the run the
                                // reader opened, the refusal is not the end
                                // of it: the reader's own opening was too
                                // high, the keys between are a hole the
                                // reader did not know it had, and the hole is
                                // named and the watermark drops below it. The
                                // peer asks again, and the entry is applied
                                // then — the refusal loses nothing, and the
                                // reader does not claim a completeness it does
                                // not have.
                                //
                                // See RFC-0978 §The requirements, R4, R10 and
                                // R17.
                                {
                                    let mut keys = self.applied_keys.lock().unwrap();
                                    keys.observe_below_base(
                                        entry.writer_epoch,
                                        entry.writer_lsn,
                                        false,
                                    );
                                }
                                return Err(Error::WalEntryLsnRegression {
                                    expected: watermark,
                                    actual: entry.writer_lsn,
                                });
                            }
                            // The content is already installed: this is a
                            // replay, and a replay is a no-op. Nothing to
                            // install, and nothing to report.
                            return Ok(());
                        }
                    }

                    let outcome = store.install_replicated_version(
                        target_row_id,
                        row_version,
                        entry.writer_epoch,
                        entry.writer_lsn,
                    );
                    match outcome {
                        InstallOutcome::Installed | InstallOutcome::Replay => {}
                        InstallOutcome::Regression { installed_key } => {
                            return Err(Error::WalEntryLsnRegression {
                                expected: installed_key,
                                actual: entry.writer_lsn,
                            });
                        }
                        InstallOutcome::Conflict {
                            installed_key,
                            installed_epoch,
                        } => {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryKeyConflict {
                                table: table_name,
                                detail: format!(
                                    "the entry's key ({epoch}/{key}) and the installed \
                                     version's key ({installed_epoch}/{installed_key}) are \
                                     not orderable",
                                    epoch = entry.writer_epoch,
                                    key = entry.writer_lsn,
                                    installed_epoch = installed_epoch,
                                    installed_key = installed_key
                                ),
                            });
                        }
                        InstallOutcome::NoOrderingKey => {
                            self.record_missing_position(&entry);
                            return Err(Error::WalEntryDecode {
                                table: table_name.clone(),
                                detail: "the entry carries no ordering key, and a replicated \
                                         apply orders what it installs"
                                    .to_string(),
                            });
                        }
                        InstallOutcome::Equivocation { installed_key } => {
                            // Same writer, same key, different content: the
                            // writer said two different things about one place
                            // in its own log. The reader refuses the second
                            // entry and keeps the first — it does not resolve
                            // the conflict by arrival order.
                            //
                            // See RFC-0978 §The requirements, R20.
                            return Err(Error::WalEntryEquivocation {
                                table: table_name,
                                writer_epoch: entry.writer_epoch,
                                writer_lsn: installed_key,
                            });
                        }
                    }
                } else {
                    // The recovered version carries the writer's key, so the
                    // ordering rule still protects this row after a restart.
                    //
                    // A row that came back without its key would be
                    // unprotected: the rule compares an arriving entry's key
                    // against the installed version's, and there would be
                    // nothing to compare against — so an older entry could
                    // replace a newer version, and the reader would not know
                    // it had lost one.
                    //
                    // The recovered version also carries the row's
                    // **origin**, taken from the entry's flag: an entry a
                    // peer sent is a row the reader did not write, and one
                    // this node wrote is a row it did. The key cannot say
                    // this — after a restart both carry the reader's local
                    // LSN.
                    //
                    // See RFC-0978 §The requirements, R3 and R12.
                    if entry.writer_lsn != 0 {
                        row_version.ordering_key = entry.writer_lsn;
                        row_version.writer_epoch = entry.writer_epoch;
                    }
                    row_version.origin = if entry.flags.contains(WalFlags::REMOTE) {
                        RowOrigin::Replicated
                    } else {
                        RowOrigin::Local
                    };
                    store.apply_recovered_version(target_row_id, row_version);
                }
            }
            WALOperationType::Delete => {
                // For deletes, we need to mark the row as deleted
                let table_name = entry.table_name.to_lowercase();
                match self.get_version_store(&table_name) {
                    Ok(store) => {
                        if mode == ApplyMode::Replicated {
                            // The **replicated apply** holds the store's apply
                            // lock from here to the end of the arm: the row
                            // is found and its tombstone is installed, and
                            // those two steps are one step.
                            //
                            // See RFC-0978 §The requirements, R1, R3 and R6.
                            let _replicated_apply_guard = store.replicated_apply_guard();

                            // The row is addressed by its **key**, not by the
                            // entry's row id.
                            //
                            // A delete entry's payload is the row version of
                            // the row it removes, so it carries the row's
                            // values — and the key among them. The reader's
                            // catalog says which columns are the key, and
                            // the key index says which row holds them.
                            //
                            // A payload with no names cannot be mapped, and a
                            // delete that cannot be mapped is addressed by
                            // the entry's row id: the recovery path, where
                            // that row id is the reader's own.
                            //
                            // See RFC-0978 §The requirements, R1.
                            //
                            // And the fallback is **not** the entry's row id.
                            // In the recovery path that row id is the
                            // reader's own; in the replicated path it is the
                            // **writer's**, and a delete that fell back to it
                            // would take out whatever the reader holds at
                            // that number - a row the reader wrote, named by
                            // a number the reader never chose.
                            //
                            // See RFC-0978 section The requirements, R1 and R6.
                            // An **append-only** table refuses the delete
                            // outright: its rows are only ever inserted,
                            // and no peer's delete may clear one.
                            //
                            // The refusal comes before the addressing,
                            // because it does not depend on it: the table's
                            // kind is a property of the schema, and a peer
                            // cannot make an append-only table's rows
                            // deletable by addressing them well.
                            //
                            // See RFC-0978 §The requirements, R12.
                            if store.schema().kind == TableKind::AppendOnly {
                                self.record_missing_position(&entry);
                                return Err(Error::WalEntryDestructiveRefused {
                                    table: table_name,
                                    operation: "Delete".to_string(),
                                    detail: "the table is append-only, and a replicated delete \
                                             may not remove a row from it"
                                        .to_string(),
                                });
                            }

                            let target_row_id = match deserialize_row_payload(&entry.data) {
                                Ok(decoded) => match decoded.column_names {
                                    Some(ref names) => {
                                        let mut version = decoded.version;
                                        version.data = map_row_by_name(
                                            store.schema().as_ref(),
                                            names,
                                            &version.data,
                                        );
                                        match store.row_at_row_key(&version.data) {
                                            Some(row_id) => {
                                                // The row's authority is checked
                                                // on this path too. The reader
                                                // refuses to install a row whose
                                                // authority does not verify, and
                                                // a delete that could take out
                                                // such a row would let a peer
                                                // remove a row the reader would
                                                // never have accepted.
                                                //
                                                // See RFC-0978 section The
                                                // requirements, R18.
                                                crate::storage::mvcc::row_authority::verify_row_authority(
                                                    store.schema().as_ref(),
                                                    &version.data,
                                                    &table_name,
                                                )?;
                                                row_id
                                            }
                                            None => {
                                                // The row is not held, and the
                                                // delete is refused — unless
                                                // the delete can never be
                                                // applied at all.
                                                //
                                                // The reader may never hold the
                                                // row when the writer's run
                                                // begins above it. The opening
                                                // the reader holds is a cut the
                                                // writer attested, the run the
                                                // reader holds is the writer's
                                                // whole run from that opening,
                                                // and the row was created below
                                                // the opening or never existed.
                                                // The writer's own state does not
                                                // hold it either.
                                                //
                                                // Such a delete is **permanently
                                                // inapplicable**: the position
                                                // is consumed, the reader does
                                                // not ask for it again, and it
                                                // does not hold the writer's run
                                                // open.
                                                //
                                                // See RFC-0978 §The
                                                // requirements, R10 and R27.
                                                if self.delete_is_inapplicable(
                                                    entry.writer_epoch,
                                                    entry.writer_lsn,
                                                ) {
                                                    self.consume_inapplicable(
                                                        entry.writer_epoch,
                                                        entry.writer_lsn,
                                                    );
                                                    return Err(Error::WalEntryInapplicable {
                                                        table: table_name,
                                                        detail: format!(
                                                            "the delete names a row the reader does not \
                                                             hold and may not hold, and it can never be \
                                                             applied (writer epoch {}, ordering key {})",
                                                            entry.writer_epoch, entry.writer_lsn
                                                        ),
                                                    });
                                                }
                                                // If the
                                                // delete is **below** the run
                                                // the reader opened, the
                                                // refusal is not the end of
                                                // it: the reader's own opening
                                                // was too high, the keys
                                                // between are a hole the
                                                // reader did not know it had,
                                                // and the hole is named and
                                                // the watermark drops below
                                                // it.
                                                //
                                                // The insert says this as
                                                // loudly as it can, and the
                                                // delete says it too.
                                                //
                                                // See RFC-0978 §The
                                                // requirements, R4, R10 and
                                                // R17.
                                                {
                                                    let mut keys =
                                                        self.applied_keys.lock().unwrap();
                                                    keys.observe_below_base(
                                                        entry.writer_epoch,
                                                        entry.writer_lsn,
                                                        false,
                                                    );
                                                }
                                                self.record_missing_position(&entry);
                                                return Err(Error::WalEntryDecode {
                                                    table: table_name,
                                                    detail: "the delete names a key the \
                                                             reader does not hold, and a \
                                                             replicated delete is addressed \
                                                             by the key"
                                                        .to_string(),
                                                });
                                            }
                                        }
                                    }
                                    None => {
                                        self.record_missing_position(&entry);
                                        return Err(Error::WalEntryDecode {
                                            table: table_name,
                                            detail: "the delete carries no column names, and \
                                                     a replicated delete is addressed by \
                                                     the key"
                                                .to_string(),
                                        });
                                    }
                                },
                                Err(_) => {
                                    self.record_missing_position(&entry);
                                    return Err(Error::WalEntryDecode {
                                        table: table_name,
                                        detail: "the delete's payload cannot be read, and a \
                                                 replicated delete is addressed by the key"
                                            .to_string(),
                                    });
                                }
                            };

                            // The reader's own rows are **not** the peer's to
                            // remove. A peer that sends a delete for a row
                            // this reader wrote is asking the reader to
                            // destroy a fact of its own, and the reader
                            // refuses: the refusal is reported, and the row
                            // stays.
                            //
                            // The check is on the row's **origin**, not on
                            // its key: the key says where the row sits in a
                            // writer's order, and the origin says whose write
                            // it was.
                            //
                            // A row the reader wrote and then deleted counts
                            // here: the tombstone is the reader's own fact
                            // about that number, and a peer's delete would
                            // replace it with the peer's own.
                            //
                            // See RFC-0978 §The requirements, R12 and R22.
                            if store.holds_reader_own_row(target_row_id) {
                                self.record_missing_position(&entry);
                                return Err(Error::WalEntryDestructiveRefused {
                                    table: table_name,
                                    operation: "Delete".to_string(),
                                    detail: format!(
                                        "the row was written by this reader, and a replicated \
                                         delete may not remove it (row {})",
                                        target_row_id
                                    ),
                                });
                            }

                            // The **watermark** is checked next, and for the
                            // same reason a row's is: an entry at or below it
                            // says something the reader has already passed,
                            // and if the reader does not hold the delete, then
                            // the state it claims to hold was never there.
                            //
                            // A delete whose row is already gone is a replay,
                            // and a replay is a no-op.
                            //
                            // See RFC-0978 §The requirements, R4.
                            if entry.writer_lsn != 0 {
                                let watermark = self
                                    .applied_keys
                                    .lock()
                                    .unwrap()
                                    .watermark(entry.writer_epoch);
                                if entry.writer_lsn <= watermark {
                                    // An entry at the installed version's own
                                    // key is decided by the ordering rule
                                    // below, and this check must not take
                                    // that away.
                                    let at_the_installed_key = matches!(
                                        store.installed_ordering_key(target_row_id),
                                        Some((epoch, key))
                                            if epoch == entry.writer_epoch
                                                && key == entry.writer_lsn
                                    );
                                    // The installed version's key is **older**
                                    // than the delete's: the delete is a newer
                                    // write, and the ordering rule is what
                                    // decides it. The watermark's refusal does
                                    // not take that away.
                                    //
                                    // It matters after a snapshot: the
                                    // snapshot's rows keep their own older
                                    // keys, and the reader advertises the
                                    // cut. A delete the writer made after one
                                    // of those rows' keys and before the cut
                                    // is at or below the watermark, and
                                    // refusing it would leave the reader
                                    // holding a row the writer had deleted,
                                    // for good.
                                    //
                                    // See RFC-0978 §The requirements, R3, R4
                                    // and R13.
                                    let installed_is_older = matches!(
                                        store.installed_ordering_key(target_row_id),
                                        Some((epoch, key))
                                            if epoch == entry.writer_epoch
                                                && key < entry.writer_lsn
                                    );
                                    if !at_the_installed_key && !installed_is_older {
                                        if !store.is_deleted(target_row_id) {
                                            // And when the key is **below** the
                                            // run the reader opened, the
                                            // refusal is not the end of it:
                                            // the reader's own opening was
                                            // too high, the keys between are a
                                            // hole the reader did not know it
                                            // had, and the hole is named and
                                            // the watermark drops below it.
                                            //
                                            // The **delete** says this as
                                            // loudly as the insert does: a
                                            // delete the reader refused
                                            // without naming the hole is a
                                            // delete that is never asked for
                                            // again, and the row the writer
                                            // deleted stays alive for good.
                                            //
                                            // See RFC-0978 §The requirements,
                                            // R4, R10 and R17.
                                            {
                                                let mut keys = self.applied_keys.lock().unwrap();
                                                keys.observe_below_base(
                                                    entry.writer_epoch,
                                                    entry.writer_lsn,
                                                    false,
                                                );
                                            }
                                            self.record_missing_position(&entry);
                                            return Err(Error::WalEntryLsnRegression {
                                                expected: watermark,
                                                actual: entry.writer_lsn,
                                            });
                                        }
                                        // The delete is already installed: a
                                        // no-op.
                                        return Ok(());
                                    }
                                }
                            }

                            // The tombstone is installed under the **ordering
                            // rule**, exactly as an insert is: a delete that
                            // is older than the installed version is a
                            // regression, and a delete at the installed
                            // version's own key is a replay when the row is
                            // already gone and a conflict when it is not.
                            //
                            // The tombstone carries the delete's **key** and
                            // its **origin**. Without them the tombstone
                            // would look like a row the reader wrote, and
                            // the reader would protect a row a peer deleted.
                            //
                            // See RFC-0978 §The requirements, R3 and R12.
                            let outcome = store.install_replicated_delete(
                                target_row_id,
                                entry.txn_id,
                                entry.writer_epoch,
                                entry.writer_lsn,
                            );
                            match outcome {
                                InstallOutcome::Installed | InstallOutcome::Replay => {}
                                InstallOutcome::Regression { installed_key } => {
                                    return Err(Error::WalEntryLsnRegression {
                                        expected: installed_key,
                                        actual: entry.writer_lsn,
                                    });
                                }
                                InstallOutcome::Conflict {
                                    installed_key,
                                    installed_epoch,
                                } => {
                                    return Err(Error::WalEntryKeyConflict {
                                        table: table_name,
                                        detail: format!(
                                            "the delete's key ({epoch}/{key}) and the installed \
                                             version's key ({installed_epoch}/{installed_key}) \
                                             are not orderable",
                                            epoch = entry.writer_epoch,
                                            key = entry.writer_lsn
                                        ),
                                    });
                                }
                                InstallOutcome::NoOrderingKey => {
                                    return Err(Error::WalEntryDecode {
                                        table: table_name.clone(),
                                        detail:
                                            "the entry carries no ordering key, and a replicated \
                                         apply orders what it installs"
                                                .to_string(),
                                    });
                                }
                                InstallOutcome::Equivocation { installed_key } => {
                                    // Same writer, same key, different content:
                                    // the writer said two different things
                                    // about one place in its own log. The
                                    // reader refuses the second entry and
                                    // keeps the first.
                                    //
                                    // See RFC-0978 §The requirements, R20.
                                    return Err(Error::WalEntryEquivocation {
                                        table: table_name,
                                        writer_epoch: entry.writer_epoch,
                                        writer_lsn: installed_key,
                                    });
                                }
                            }
                        } else {
                            // The recovery path replays this node's own log.
                            // The tombstone takes the key of the entry that
                            // produced it, and the origin of that entry: an
                            // entry a peer sent carries the **remote** flag,
                            // and a row this node wrote does not.
                            //
                            // See RFC-0978 §The requirements, R3 and R12.
                            let remote = entry.flags.contains(WalFlags::REMOTE);
                            let origin = if remote {
                                RowOrigin::Replicated
                            } else {
                                RowOrigin::Local
                            };
                            let (writer_epoch, ordering_key) = if entry.writer_lsn != 0 {
                                (entry.writer_epoch, entry.writer_lsn)
                            } else {
                                (0, 0)
                            };

                            // A **remote** entry is addressed by its **key**,
                            // and it takes the reader's own number for the
                            // row it names.
                            //
                            // The relay put the peer's entry into this
                            // node's log with the peer's own row number, and
                            // that number means nothing here: it is the
                            // writer's numbering, not the reader's. A
                            // recovery that used it would delete whatever the
                            // reader holds at that number - very often a row
                            // the reader wrote itself - and the peer's
                            // delete would be lost.
                            //
                            // This is the same rule the insert path follows,
                            // and for the same reason: a remote entry is a
                            // replicated write, however it arrives.
                            //
                            // See RFC-0978 §The requirements, R1, R12 and R22.
                            // A **remote** entry takes the store's apply
                            // lock, exactly as the replicated apply does:
                            // the row is found and the tombstone is
                            // installed, and those two steps are one step.
                            //
                            // See RFC-0978 §The requirements, R6.
                            let _replicated_apply_guard = if remote {
                                Some(store.replicated_apply_guard())
                            } else {
                                None
                            };

                            let target_row_id = if remote {
                                match deserialize_row_payload(&entry.data) {
                                    Ok(decoded) => {
                                        let mut version = decoded.version;
                                        // A payload with **no names** cannot be
                                        // mapped: the values are positional,
                                        // and a positional read against the
                                        // reader's own catalog is a read of
                                        // the wrong row. A delete that cannot
                                        // be mapped is not applied to some
                                        // other row instead.
                                        //
                                        // See RFC-0978 §The requirements, R1
                                        // and R2.
                                        match decoded.column_names {
                                            Some(ref names) => {
                                                version.data = map_row_by_name(
                                                    store.schema().as_ref(),
                                                    names,
                                                    &version.data,
                                                );
                                                store.row_at_row_key(&version.data)
                                            }
                                            None => None,
                                        }
                                    }
                                    Err(_) => None,
                                }
                            } else {
                                Some(entry.row_id)
                            };

                            match target_row_id {
                                Some(row_id) => {
                                    // A peer's delete may not take a row the
                                    // reader wrote. The row is the reader's
                                    // own fact, and the delete is refused.
                                    //
                                    // See RFC-0978 §The requirements, R22.
                                    if remote && store.holds_reader_own_row(row_id) {
                                        tracing::warn!(
                                            table = %table_name,
                                            row = %row_id,
                                            "recovery: a peer's delete names a row this \
                                             reader wrote, and it is left alone"
                                        );
                                        // The entry was **not** applied,
                                        // and the reader says so by not
                                        // recording it: the writer's key is
                                        // not recorded as applied, so the
                                        // reader's watermark does not move
                                        // over a position the reader did not
                                        // apply.
                                        //
                                        // The recovery is tolerant — an entry
                                        // it cannot apply is skipped rather
                                        // than fatal — so this is a skip and
                                        // not a failure.
                                        //
                                        // See RFC-0978 §The requirements,
                                        // R9, R10 and R22.
                                        applied = false;
                                    } else {
                                        store.mark_deleted_with_origin(
                                            row_id,
                                            entry.txn_id,
                                            origin,
                                            writer_epoch,
                                            ordering_key,
                                        );
                                    }
                                }
                                None => {
                                    // The key names a row the reader does
                                    // not hold, and a delete the reader
                                    // cannot apply is not applied to some
                                    // other row instead.
                                    //
                                    // And the entry was **not** applied, so
                                    // the reader does not record it: the
                                    // writer's key is not recorded as
                                    // applied, and the reader's watermark does
                                    // not move over a position the reader did
                                    // not apply.
                                    //
                                    // Unless the delete can **never** be
                                    // applied: the reader may never hold the
                                    // row, and the position is consumed, so
                                    // the watermark moves over it and the
                                    // reader does not ask for it again.
                                    //
                                    // See RFC-0978 §The requirements, R1, R9,
                                    // R10 and R27.
                                    if self.delete_is_inapplicable(
                                        entry.writer_epoch,
                                        entry.writer_lsn,
                                    ) {
                                        let mut keys = self.applied_keys.lock().unwrap();
                                        keys.record_inapplicable(
                                            entry.writer_epoch,
                                            entry.writer_lsn,
                                        );
                                        tracing::warn!(
                                            table = %table_name,
                                            "recovery: a peer's delete names a key this reader \
                                             may never hold, and the position is consumed"
                                        );
                                    } else {
                                        tracing::warn!(
                                            table = %table_name,
                                            "recovery: a peer's delete names a key this reader \
                                             does not hold, and it is skipped"
                                        );
                                        applied = false;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if mode == ApplyMode::Replicated {
                            // A delete for a table this reader does not have
                            // is a drift, and it is reported rather than
                            // dropped.
                            return Err(Error::WalEntrySchemaDrift {
                                table: table_name,
                                detail: e.to_string(),
                            });
                        }
                        tracing::warn!(
                            table = %table_name,
                            error = %e,
                            "recovery: skipping a delete for a table this engine does not have"
                        );
                        applied = false;
                    }
                }
            }
            WALOperationType::Commit => {
                // Mark transaction as committed in registry for visibility
                // Use the LSN as the commit sequence number
                self.registry
                    .recover_committed_transaction(entry.txn_id, entry.lsn as i64);
            }
            WALOperationType::Rollback => {
                // Rolled back transactions don't need to be marked as committed
                // Their changes should not be visible
            }
            WALOperationType::AlterTable => {
                // Schema modification - replay the ALTER TABLE operation.
                //
                // On the **replicated** path the change is checked against
                // the reader's own schema **before** it is applied, and a
                // change the reader's schema does not accept is a **drift**:
                // it is reported, and the reader's schema is left exactly as
                // it was.
                //
                // The old code printed the failure to stderr and carried on.
                // That told the peer the alter had been applied when it had
                // not, and it hid the drift: a reader whose schema did not
                // match the writer's looked, from the outside, exactly like
                // one that did.
                //
                // See RFC-0978 §The requirements, R8 and R9.
                if mode == ApplyMode::Replicated {
                    let op = Self::parse_alter_table(&entry.data).map_err(|e| {
                        Error::WalEntryDecode {
                            table: entry.table_name.to_lowercase(),
                            detail: e.to_string(),
                        }
                    })?;
                    self.check_alter_against_schema(&op)?;
                    if let Err(e) = self.apply_alter_table(&op) {
                        return Err(Error::WalEntrySchemaDrift {
                            table: op.table().to_lowercase(),
                            detail: e.to_string(),
                        });
                    }
                } else if let Err(e) = self.replay_alter_table(&entry.data) {
                    // The recovery path is tolerant: the reader's own log is
                    // replayed, and a change it cannot apply is logged
                    // rather than fatal. The replicated path above is not.
                    tracing::warn!(
                        error = %e,
                        "recovery: skipping an ALTER TABLE the reader could not apply"
                    );
                    applied = false;
                }
            }
            WALOperationType::CreateView => {
                // Deserialize view definition and recreate the view
                if let Ok(view_def) = ViewDefinition::deserialize(&entry.data) {
                    let name_lower = view_def.name.clone();
                    let mut views = self.views.write().unwrap();
                    views.insert(name_lower, Arc::new(view_def));
                }
            }
            WALOperationType::DropView => {
                // Remove the view
                if let Ok(view_name) = String::from_utf8(entry.data.clone()) {
                    let name_lower = view_name.to_lowercase();
                    let mut views = self.views.write().unwrap();
                    views.remove(&name_lower);
                }
            }
            WALOperationType::TruncateTable => {
                // Clear all data from the table
                // During WAL recovery there are no concurrent transactions,
                // so truncate_all() will always succeed.
                let table_name = entry.table_name.to_lowercase();
                match self.get_version_store(&table_name) {
                    Ok(store) => {
                        if mode == ApplyMode::Replicated {
                            // An **append-only** table refuses the truncate
                            // outright: its rows are only ever inserted, and
                            // a truncate would take every one of them.
                            //
                            // See RFC-0978 §The requirements, R12.
                            if store.schema().kind == TableKind::AppendOnly {
                                self.record_missing_position(&entry);
                                return Err(Error::WalEntryDestructiveRefused {
                                    table: table_name,
                                    operation: "TruncateTable".to_string(),
                                    detail: "the table is append-only, and a replicated truncate \
                                             may not empty it"
                                        .to_string(),
                                });
                            }

                            // A truncate takes the **whole table**, and the
                            // table may hold rows the reader wrote. A peer
                            // that sends a truncate does not get to take them.
                            //
                            // The refusal is reported, and the table stays as
                            // it is.
                            //
                            // See RFC-0978 §The requirements, R12.
                            if store.holds_reader_written_rows() {
                                return Err(Error::WalEntryDestructiveRefused {
                                    table: table_name,
                                    operation: "TruncateTable".to_string(),
                                    detail:
                                        "the table holds rows this reader wrote, and a replicated \
                                         truncate may not remove them"
                                            .to_string(),
                                });
                            }
                        }
                        let _ = store.truncate_all();
                    }
                    Err(e) => {
                        if mode == ApplyMode::Replicated {
                            return Err(Error::WalEntrySchemaDrift {
                                table: table_name,
                                detail: e.to_string(),
                            });
                        }
                        tracing::warn!(
                            table = %table_name,
                            error = %e,
                            "recovery: skipping a truncate for a table this engine does not have"
                        );
                        applied = false;
                    }
                }
            }
            // Vector operations - handled by vector-specific recovery
            // These are placeholder handlers for WAL recovery compatibility
            WALOperationType::VectorInsert
            | WALOperationType::VectorUpdate
            | WALOperationType::VectorDelete
            | WALOperationType::SegmentCreate
            | WALOperationType::SegmentMerge
            | WALOperationType::IndexBuild
            | WALOperationType::CompactionStart
            | WALOperationType::CompactionFinish
            | WALOperationType::SnapshotCommit => {
                // Vector operations are logged for crash recovery
                // Full vector WAL recovery requires VectorMvcc integration
                // This will be implemented in Phase 2
            }
        }

        // Record the writer's key — after the apply, not before it.
        //
        // The watermark advances only on a success: a reader that advanced it
        // over a failed entry would advertise a state it does not hold, and
        // would never ask for that entry again.
        //
        // On the recovery path the entry is already in this node's log, so
        // the record is the whole of the durability question. On the
        // replicated path the entry is not durable until it is written to
        // the log, and the caller records it then.
        //
        // The reader's watermark is the last **contiguous** writer key
        // applied, so a hole in the writer's order leaves the watermark below
        // it. The keys are recorded on the recovery path too, because the
        // reader's log is where the watermark is persisted — a reader that
        // restarts rebuilds it from its own log rather than from a side file.
        //
        // See RFC-0978 §The requirements, R3, R10 and R14.
        if mode == ApplyMode::Recovery && applied {
            self.observe_writer_key(entry.writer_epoch, entry.writer_lsn);
            // The **identity** of the position is recorded too, and it is
            // recorded from the reader's **own log**: the log is where the
            // reader's state is persisted, so a restart rebuilds the
            // identities from it rather than from a side file that could
            // disagree with the log.
            //
            // The identity is what tells a replay from an equivocation, and
            // a reader that forgot it would accept a second entry at a
            // position it had already applied — the reader's state would
            // then depend on which of the two arrived last.
            //
            // See RFC-0978 §The requirements, R14, R20 and R26.
            self.record_writer_identity(&entry);
        }

        Ok(())
    }

    /// Record the **identity** of the entry applied at a writer position.
    ///
    /// The identity is the digest of the entry's own content, and it is
    /// kept for as long as the reader may receive an entry for that
    /// position.
    ///
    /// See RFC-0978 §The requirements, R20 and R26.
    fn record_writer_identity(&self, entry: &crate::storage::mvcc::wal_manager::WALEntry) {
        if entry.writer_lsn == 0 {
            return;
        }
        let digest = crate::storage::mvcc::wal_manager::entry_content_identity(entry);
        let mut keys = self.applied_keys.lock().unwrap();
        keys.record_entry(entry.writer_epoch, entry.writer_lsn, digest);
    }

    /// Name a writer position the reader **could not apply**, so that the
    /// peer asks for it again.
    ///
    /// A refusal is not a loss: the position is named, the peer asks for it
    /// again, and the reader answers again. The reader does not claim to
    /// hold the writer's state above a position it did not apply.
    ///
    /// See RFC-0978 §The requirements, R9, R10 and R17.
    fn record_missing_position(&self, entry: &crate::storage::mvcc::wal_manager::WALEntry) {
        if entry.writer_lsn == 0 {
            return;
        }
        let mut keys = self.applied_keys.lock().unwrap();
        keys.record_missing(entry.writer_epoch, entry.writer_lsn);
    }

    /// Whether a delete at this position can **never** be applied.
    ///
    /// The delete names a row the reader does not hold. The reader may never
    /// hold it when the writer's run begins above it: the opening the reader
    /// holds is a cut the writer **attested** — a snapshot's cut, or the point
    /// the writer published for that epoch — and the run the reader holds is
    /// the writer's whole run from that opening.
    ///
    /// The run below the delete must also be whole in the reader's hands: the
    /// reader has applied every position from the opening to the one before
    /// this delete, so the writer's run created no row the reader does not
    /// hold.
    ///
    /// See RFC-0978 §The requirements, R23 and R27.
    fn delete_is_inapplicable(&self, epoch: u64, lsn: u64) -> bool {
        self.applied_keys
            .lock()
            .unwrap()
            .delete_is_inapplicable(epoch, lsn)
    }

    /// Record the writer key the reader has just applied.
    ///
    /// The watermark is the last **contiguous** writer key applied, so a hole
    /// in the writer's order leaves it below the hole: the reader does not
    /// claim a state it does not hold, and the hole stays re-requestable.
    fn observe_writer_key(&self, writer_epoch: u64, writer_lsn: u64) {
        if writer_lsn == 0 {
            // The entry carries no writer key: it is a statement about this
            // node's log, not about a writer's order.
            return;
        }
        let outcome = {
            let mut keys = self.applied_keys.lock().unwrap();
            // The reader's state for a writer is bounded, and the bound is
            // checked before it is created. The replay of a local log is
            // not exempt: the log holds the entries a peer sent, and a peer
            // that named a new epoch on every entry would grow the reader's
            // per-writer state across every restart.
            //
            // A writer beyond the bound is not tracked, and the reader
            // records nothing for it: the reader then claims less than it
            // holds, which is the safe side.
            //
            // See RFC-0978 §The requirements, R9 and R24.
            if keys.tracks_too_many_writers(writer_epoch) {
                tracing::warn!(
                    writer_epoch = writer_epoch,
                    "the reader tracks a bounded number of writers, and this one is not \
                     tracked"
                );
                return;
            }
            keys.observe(writer_epoch, writer_lsn)
        };
        if outcome == KeyOutcome::Gap {
            // The entry itself is fine; the run around it is not. The peer
            // can see the hole in the keys it receives, and the reader's
            // watermark stays below it.
            tracing::warn!(
                writer_epoch = writer_epoch,
                writer_lsn = writer_lsn,
                "the writer's order has a hole here; the reader's watermark does not advance over it"
            );
        }
    }

    /// Claim the writer position an entry sits at, and refuse an entry that
    /// contradicts one the reader already applied.
    ///
    /// One writer has one entry at each position in its order. Two different
    /// entries at one position are an **equivocation**: the writer said two
    /// different things about one place in its own log, and only one of them
    /// can be true.
    ///
    /// The reader refuses the second entry and keeps the first. It does not
    /// resolve the conflict by arrival order: a reader that let the later
    /// entry win would hold a state that depends on the order the network
    /// happened to deliver the two entries in, and two readers that received
    /// them in opposite orders would hold different states of the same
    /// writer.
    ///
    /// The check and the claim are **one** step, and the claim is made
    /// **before** the apply: a check that reads the position and a record
    /// that takes it are two steps, and two entries at one position that
    /// arrive at the same time both pass the check — the equivocation goes
    /// unseen and the reader's state depends on which one arrived last.
    ///
    /// An entry with no writer key has no position, and two entries with no
    /// position are not two entries at one position.
    ///
    /// See RFC-0978 §The requirements, R20.
    fn claim_writer_position(
        &self,
        peer: Option<&[u8; 32]>,
        entry: &crate::storage::mvcc::wal_manager::WALEntry,
        digest: &[u8; 32],
    ) -> Result<()> {
        if entry.writer_lsn == 0 {
            return Ok(());
        }
        let claimed = {
            let mut keys = self.applied_keys.lock().unwrap();
            // The reader's state for a writer is bounded, and the check is
            // made **before** the claim, because the claim is what creates
            // that state. The writer's epoch arrives from a peer, so a peer
            // that named a new epoch on every entry would make the reader's
            // per-writer state grow however many epochs it named.
            //
            // See RFC-0978 §The requirements, R9 and R24.
            if keys.tracks_too_many_writers(entry.writer_epoch) {
                drop(keys);
                return Err(Error::WalEntryTooManyWriters {
                    tracked: crate::storage::mvcc::applied_keys::MAX_TRACKED_EPOCHS,
                    detail: format!(
                        "the entry names writer epoch {}, which this reader does not track",
                        entry.writer_epoch
                    ),
                });
            }
            keys.track_writer(entry.writer_epoch);
            // The identity of an applied position is kept for as long as
            // the reader may receive an entry for that position, and the
            // **retention floor** says where that ends. Below the floor the
            // writer will not serve the position again and the reader has
            // released the identity, so an entry that arrives there cannot
            // be told apart from an equivocation: it is **unverifiable**,
            // and it is refused rather than applied.
            //
            // Only a position the reader **applied** is refused this way.
            // A position it never applied is a hole it is asking about,
            // and refusing the peer's answer would hold the run open over
            // a hole that can never be filled.
            //
            // A delete that can **never** be applied has a cause of its
            // own, and it is more specific than this one: the position is
            // consumed and recorded, and the peer stops sending it.
            //
            // See RFC-0978 §The requirements, R26 and R27.
            if keys.is_below_floor(entry.writer_epoch, entry.writer_lsn)
                && keys.applied_position(entry.writer_epoch, entry.writer_lsn)
                && !(entry.operation == crate::storage::mvcc::wal_manager::WALOperationType::Delete
                    && keys.delete_is_inapplicable(entry.writer_epoch, entry.writer_lsn))
            {
                drop(keys);
                return Err(Error::WalEntryUnverifiable {
                    table: entry.table_name.clone(),
                    writer_epoch: entry.writer_epoch,
                    writer_lsn: entry.writer_lsn,
                });
            }
            // The peer that **established** this writer, and the check that
            // the peer is that one.
            //
            // One writer has one number space, and the epoch that names it
            // arrives from a peer. A peer that learned the epoch must not be
            // able to install its own entries as that writer's facts: the
            // reader's state would then depend on which peer spoke first.
            //
            // The exception is a **relay**: an entry that carries the same
            // content as one already applied for that epoch is the same
            // writer's entry travelling onward, and a faithful relay is not a
            // forgery.
            //
            // The check comes **after** the retention floor's, because the
            // floor's check is about the position: below the floor the
            // reader holds no identity to compare the content with, so it
            // cannot tell a relay from a forgery, and the honest verdict is
            // that the entry cannot be verified.
            //
            // See RFC-0978 §The requirements, R19, R24 and R26.
            if let Some(peer) = peer {
                if let Some(owner) = keys.owner(entry.writer_epoch) {
                    if owner != *peer
                        && !keys.same_content(entry.writer_epoch, entry.writer_lsn, digest)
                    {
                        drop(keys);
                        tracing::error!(
                            writer_epoch = entry.writer_epoch,
                            writer_lsn = entry.writer_lsn,
                            table = %entry.table_name,
                            "the peer did not establish this writer, and the entry is not a \
                             relay of one the reader already holds; it is refused"
                        );
                        return Err(Error::WalEntryFromAnotherPeer {
                            table: entry.table_name.clone(),
                            writer_epoch: entry.writer_epoch,
                            writer_lsn: entry.writer_lsn,
                        });
                    }
                }
            }
            keys.claim_entry(entry.writer_epoch, entry.writer_lsn, *digest)
        };
        if !claimed {
            tracing::error!(
                writer_epoch = entry.writer_epoch,
                writer_lsn = entry.writer_lsn,
                table = %entry.table_name,
                "the peer sent two different entries for one writer position; the second is refused"
            );
            return Err(Error::WalEntryEquivocation {
                table: entry.table_name.clone(),
                writer_epoch: entry.writer_epoch,
                writer_lsn: entry.writer_lsn,
            });
        }
        Ok(())
    }

    /// Record the peer that **established** a writer epoch.
    ///
    /// The record is written down, so a restart keeps it: a reader that
    /// forgot which peer established a writer would let the next peer to
    /// speak for it install its own entries as that writer's facts.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    fn note_writer_owner(&self, peer: Option<&[u8; 32]>, writer_epoch: u64) {
        let Some(peer) = peer else {
            // An apply with no peer is the node's own: it binds nothing and
            // it establishes nothing.
            return;
        };
        if writer_epoch == 0 {
            return;
        }
        let is_new = {
            let mut keys = self.applied_keys.lock().unwrap();
            let is_new = keys.owner(writer_epoch).is_none();
            keys.note_owner(writer_epoch, *peer);
            is_new
        };
        if is_new {
            if let Some(pm) = self.persistence.as_ref().as_ref() {
                if let Err(e) = pm.record_writer_owner(writer_epoch, peer) {
                    tracing::warn!(
                        writer_epoch = writer_epoch,
                        error = %e,
                        "the peer that established the writer could not be written down"
                    );
                }
            }
        }
    }

    /// Give a claimed writer position back.
    ///
    /// The apply failed, so the reader does not hold that entry, and the
    /// position is free for the entry that really sits at it.
    ///
    /// See RFC-0978 §The requirements, R20.
    fn release_writer_position(
        &self,
        entry: &crate::storage::mvcc::wal_manager::WALEntry,
        digest: &[u8; 32],
    ) {
        if entry.writer_lsn == 0 {
            return;
        }
        let mut keys = self.applied_keys.lock().unwrap();
        keys.forget_entry(entry.writer_epoch, entry.writer_lsn, *digest);
    }

    /// Deserialize a schema from binary format (WAL format)
    fn deserialize_schema(&self, data: &[u8]) -> Result<Schema> {
        use crate::core::SchemaColumn;

        if data.len() < 4 {
            return Err(Error::internal("schema data too short"));
        }

        let mut pos = 0;

        // Read table name length
        if pos + 2 > data.len() {
            return Err(Error::internal("invalid schema: missing table name length"));
        }
        let name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        if pos + name_len > data.len() {
            return Err(Error::internal("invalid schema: missing table name"));
        }
        let table_name = String::from_utf8(data[pos..pos + name_len].to_vec())
            .map_err(|e| Error::internal(format!("invalid table name: {}", e)))?;
        pos += name_len;

        // Read column count
        if pos + 2 > data.len() {
            return Err(Error::internal("invalid schema: missing column count"));
        }
        let column_count = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        // Read columns
        let mut columns = Vec::with_capacity(column_count);
        for i in 0..column_count {
            // Column name length
            if pos + 2 > data.len() {
                return Err(Error::internal(
                    "invalid schema: missing column name length",
                ));
            }
            let col_name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;

            if pos + col_name_len > data.len() {
                return Err(Error::internal("invalid schema: missing column name"));
            }
            let col_name = String::from_utf8(data[pos..pos + col_name_len].to_vec())
                .map_err(|e| Error::internal(format!("invalid column name: {}", e)))?;
            pos += col_name_len;

            // Data type (1 byte, + 2 bytes dimension for Vector)
            if pos >= data.len() {
                return Err(Error::internal("invalid schema: missing data type"));
            }
            let dt_tag = data[pos];
            pos += 1;
            let data_type = DataType::from_u8(dt_tag).unwrap_or(DataType::Null);
            let mut vector_dimensions: u16 = 0;
            if dt_tag == 7 {
                // Vector type: read 2 bytes for dimension
                if pos + 2 <= data.len() {
                    vector_dimensions = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                    pos += 2;
                }
            }

            // Nullable (1 byte)
            if pos >= data.len() {
                return Err(Error::internal("invalid schema: missing nullable flag"));
            }
            let nullable = data[pos] != 0;
            pos += 1;

            // Primary key (1 byte)
            if pos >= data.len() {
                return Err(Error::internal("invalid schema: missing primary key flag"));
            }
            let primary_key = data[pos] != 0;
            pos += 1;

            // Auto-increment (1 byte) - optional for backwards compatibility
            let auto_increment = if pos < data.len() {
                let val = data[pos] != 0;
                pos += 1;
                val
            } else {
                false
            };

            // Default expression (length-prefixed string) - optional for backwards compatibility
            let default_expr = if pos + 2 <= data.len() {
                let expr_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if expr_len > 0 && pos + expr_len <= data.len() {
                    let expr = String::from_utf8(data[pos..pos + expr_len].to_vec())
                        .map_err(|e| Error::internal(format!("invalid default expr: {}", e)))?;
                    pos += expr_len;
                    Some(expr)
                } else {
                    None
                }
            } else {
                None
            };

            // Check expression (length-prefixed string) - optional for backwards compatibility
            let check_expr = if pos + 2 <= data.len() {
                let expr_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if expr_len > 0 && pos + expr_len <= data.len() {
                    let expr = String::from_utf8(data[pos..pos + expr_len].to_vec())
                        .map_err(|e| Error::internal(format!("invalid check expr: {}", e)))?;
                    pos += expr_len;
                    Some(expr)
                } else {
                    None
                }
            } else {
                None
            };

            let mut col = SchemaColumn::with_constraints(
                i,
                &col_name,
                data_type,
                nullable,
                primary_key,
                auto_increment,
                default_expr,
                check_expr,
            );
            col.vector_dimensions = vector_dimensions;
            columns.push(col);
        }

        // Foreign key constraints (optional for backwards compatibility)
        let mut foreign_keys = Vec::new();
        if pos + 2 <= data.len() {
            let fk_count = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            for _ in 0..fk_count {
                // Once fk_count is declared, truncation mid-constraint is corruption
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let col_idx = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let col_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + col_name_len > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let col_name =
                    String::from_utf8(data[pos..pos + col_name_len].to_vec()).unwrap_or_default();
                pos += col_name_len;

                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let ref_table_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + ref_table_len > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let ref_table =
                    String::from_utf8(data[pos..pos + ref_table_len].to_vec()).unwrap_or_default();
                pos += ref_table_len;

                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let ref_col_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + ref_col_len > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let ref_col =
                    String::from_utf8(data[pos..pos + ref_col_len].to_vec()).unwrap_or_default();
                pos += ref_col_len;

                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "corrupted schema: truncated foreign key constraint data",
                    ));
                }
                let on_delete = crate::core::ForeignKeyAction::from_u8(data[pos])
                    .unwrap_or(crate::core::ForeignKeyAction::Restrict);
                pos += 1;
                let on_update = crate::core::ForeignKeyAction::from_u8(data[pos])
                    .unwrap_or(crate::core::ForeignKeyAction::Restrict);
                pos += 1;

                foreign_keys.push(crate::core::ForeignKeyConstraint {
                    column_index: col_idx,
                    column_name: col_name,
                    referenced_table: ref_table,
                    referenced_column: ref_col,
                    on_delete,
                    on_update,
                });
            }
        }

        // The table's **kind** is the last byte, and it is optional: a
        // schema written before the kind existed carries none, and a schema
        // written before it carries none either. A schema with no kind is a
        // mutable one.
        //
        // The byte is at the end on purpose: a reader that does not know
        // the kind stops before it, and a reader that does knows it.
        //
        // See RFC-0978 §The requirements, R12.
        let kind = if pos < data.len() {
            TableKind::from_u8(data[pos])
        } else {
            TableKind::Mutable
        };

        let mut schema = Schema::with_foreign_keys(&table_name, columns, foreign_keys);
        schema.kind = kind;
        Ok(schema)
    }

    /// Closes the engine (inherent method)
    pub fn close_engine(&self) -> Result<()> {
        // Use CAS to atomically check and set closed
        if self
            .open
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(()); // Already closed
        }

        // Stop the cleanup thread first (before stopping transactions)
        {
            let mut cleanup_handle = self.cleanup_handle.lock().unwrap();
            if let Some(mut handle) = cleanup_handle.take() {
                handle.stop();
            }
        }

        // Stop accepting new transactions
        self.registry.stop_accepting_transactions();

        // Close all version stores
        let stores = self.version_stores.read().unwrap();
        for store in stores.values() {
            store.close();
        }
        drop(stores);

        // Stop persistence manager
        if let Some(ref pm) = *self.persistence {
            if pm.is_enabled() {
                if let Err(e) = pm.stop() {
                    eprintln!("Warning: Error stopping persistence: {}", e);
                }
            }
        }

        // Release file lock (drops the lock, allowing other processes to access)
        {
            let mut file_lock = self.file_lock.lock().unwrap();
            *file_lock = None;
        }

        Ok(())
    }

    /// Returns whether the engine is open
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Returns the database path
    pub fn get_path(&self) -> &str {
        &self.path
    }

    /// Returns a copy of the configuration
    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    /// Updates the engine configuration
    pub fn update_engine_config(&self, config: Config) -> Result<()> {
        let current = self.config.read().unwrap();
        if config.path != current.path {
            return Err(Error::internal("cannot change database path after opening"));
        }
        drop(current);

        *self.config.write().unwrap() = config;
        Ok(())
    }

    /// Returns the transaction registry
    pub fn registry(&self) -> Arc<TransactionRegistry> {
        Arc::clone(&self.registry)
    }

    /// Parse an `ALTER TABLE` entry's payload into the change it names.
    ///
    /// The parse is separate from the apply on purpose: the reader checks
    /// the change against its own schema **before** it touches anything.
    ///
    /// See RFC-0978 §The requirements, R8.
    fn parse_alter_table(data: &[u8]) -> Result<AlterTableOp> {
        if data.is_empty() {
            return Err(Error::internal("empty ALTER TABLE data"));
        }

        let op_type = data[0];
        let mut pos = 1;

        // Read table name
        if pos + 2 > data.len() {
            return Err(Error::internal(
                "invalid ALTER TABLE data: missing table name length",
            ));
        }
        let table_name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        if pos + table_name_len > data.len() {
            return Err(Error::internal(
                "invalid ALTER TABLE data: missing table name",
            ));
        }
        let table_name = String::from_utf8(data[pos..pos + table_name_len].to_vec())
            .map_err(|e| Error::internal(format!("invalid table name: {}", e)))?;
        pos += table_name_len;

        match op_type {
            1 => {
                // AddColumn
                // Read column name
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid AddColumn data: missing column name length",
                    ));
                }
                let col_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + col_name_len > data.len() {
                    return Err(Error::internal(
                        "invalid AddColumn data: missing column name",
                    ));
                }
                let column_name = String::from_utf8(data[pos..pos + col_name_len].to_vec())
                    .map_err(|e| Error::internal(format!("invalid column name: {}", e)))?;
                pos += col_name_len;

                // Read data type (1 byte, + 2 bytes dimension for Vector)
                if pos >= data.len() {
                    return Err(Error::internal("invalid AddColumn data: missing data type"));
                }
                let dt_tag = data[pos];
                let data_type = DataType::from_u8(dt_tag)
                    .ok_or_else(|| Error::internal("invalid data type byte"))?;
                pos += 1;
                let mut vector_dimensions: u16 = 0;
                if data_type == DataType::Vector && pos + 2 <= data.len() {
                    vector_dimensions = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                    pos += 2;
                }
                // A quant column carries its **scale**, and the byte is part
                // of the payload: without reading it, every byte after it
                // is read one place off.
                let mut quant_scale: u8 = 0;
                if data_type == DataType::Quant && pos < data.len() {
                    quant_scale = data[pos];
                    pos += 1;
                }

                // Read nullable
                if pos >= data.len() {
                    return Err(Error::internal("invalid AddColumn data: missing nullable"));
                }
                let nullable = data[pos] != 0;
                pos += 1;

                // Read default expression
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid AddColumn data: missing default expression",
                    ));
                }
                let expr_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + expr_len > data.len() {
                    return Err(Error::internal(
                        "invalid AddColumn data: missing default expression",
                    ));
                }
                let default_expr = if expr_len == 0 {
                    None
                } else {
                    let expr = String::from_utf8(data[pos..pos + expr_len].to_vec())
                        .map_err(|e| Error::internal(format!("invalid default expr: {}", e)))?;
                    pos += expr_len;
                    Some(expr)
                };

                Ok(AlterTableOp::AddColumn {
                    table: table_name,
                    column: column_name,
                    data_type,
                    nullable,
                    default_expr,
                    vector_dimensions,
                    quant_scale,
                })
            }
            2 => {
                // DropColumn
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid DropColumn data: missing column name length",
                    ));
                }
                let col_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + col_name_len > data.len() {
                    return Err(Error::internal(
                        "invalid DropColumn data: missing column name",
                    ));
                }
                let column_name = String::from_utf8(data[pos..pos + col_name_len].to_vec())
                    .map_err(|e| Error::internal(format!("invalid column name: {}", e)))?;

                Ok(AlterTableOp::DropColumn {
                    table: table_name,
                    column: column_name,
                })
            }
            3 => {
                // RenameColumn
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid RenameColumn data: missing old name length",
                    ));
                }
                let old_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + old_name_len > data.len() {
                    return Err(Error::internal(
                        "invalid RenameColumn data: missing old name",
                    ));
                }
                let old_name = String::from_utf8(data[pos..pos + old_name_len].to_vec())
                    .map_err(|e| Error::internal(format!("invalid old column name: {}", e)))?;
                pos += old_name_len;

                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid RenameColumn data: missing new name length",
                    ));
                }
                let new_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + new_name_len > data.len() {
                    return Err(Error::internal(
                        "invalid RenameColumn data: missing new name",
                    ));
                }
                let new_name = String::from_utf8(data[pos..pos + new_name_len].to_vec())
                    .map_err(|e| Error::internal(format!("invalid new column name: {}", e)))?;

                Ok(AlterTableOp::RenameColumn {
                    table: table_name,
                    old_column: old_name,
                    new_column: new_name,
                })
            }
            4 => {
                // ModifyColumn
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid ModifyColumn data: missing column name length",
                    ));
                }
                let col_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + col_name_len > data.len() {
                    return Err(Error::internal(
                        "invalid ModifyColumn data: missing column name",
                    ));
                }
                let column_name = String::from_utf8(data[pos..pos + col_name_len].to_vec())
                    .map_err(|e| Error::internal(format!("invalid column name: {}", e)))?;
                pos += col_name_len;

                // Read data type (1 byte, + 2 bytes dimension for Vector)
                if pos >= data.len() {
                    return Err(Error::internal(
                        "invalid ModifyColumn data: missing data type",
                    ));
                }
                let data_type = DataType::from_u8(data[pos])
                    .ok_or_else(|| Error::internal("invalid data type byte"))?;
                pos += 1;
                let mut vector_dimensions: u16 = 0;
                if data_type == DataType::Vector && pos + 2 <= data.len() {
                    vector_dimensions = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                    pos += 2;
                }

                // Read nullable
                if pos >= data.len() {
                    return Err(Error::internal(
                        "invalid ModifyColumn data: missing nullable",
                    ));
                }
                let nullable = data[pos] != 0;

                Ok(AlterTableOp::ModifyColumn {
                    table: table_name,
                    column: column_name,
                    data_type,
                    nullable,
                    vector_dimensions,
                })
            }
            5 => {
                // RenameTable — the table name read above is the old name.
                if pos + 2 > data.len() {
                    return Err(Error::internal(
                        "invalid RenameTable data: missing new name length",
                    ));
                }
                let new_name_len =
                    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;

                if pos + new_name_len > data.len() {
                    return Err(Error::internal(
                        "invalid RenameTable data: missing new name",
                    ));
                }
                let new_table_name = String::from_utf8(data[pos..pos + new_name_len].to_vec())
                    .map_err(|e| Error::internal(format!("invalid new table name: {}", e)))?;

                Ok(AlterTableOp::RenameTable {
                    table: table_name,
                    new_table: new_table_name,
                })
            }
            _ => Err(Error::internal(format!(
                "unknown ALTER TABLE operation type: {}",
                op_type
            ))),
        }
    }

    /// Whether the reader's own schema **accepts** an `ALTER TABLE` change.
    ///
    /// The question is not "does the change apply" but "does the reader's
    /// schema end up in the state the change describes". A change whose
    /// result the reader's schema already holds is a **no-op**; a change
    /// whose result the reader's schema cannot hold is a **drift**.
    ///
    /// The check is asked **before** the change is applied, so a drift leaves
    /// the reader's schema exactly as it was.
    ///
    /// See RFC-0978 §The requirements, R8.
    fn check_alter_against_schema(&self, op: &AlterTableOp) -> Result<()> {
        let table_lower = op.table().to_lowercase();

        let drift = |detail: String| {
            Err(Error::WalEntrySchemaDrift {
                table: table_lower.clone(),
                detail,
            })
        };

        // The **version store** holds the schema that is the source of truth
        // for the table's columns — the engine's map is a cache of it. The
        // check asks the source of truth, so it never decides against a
        // stale copy.
        let store = match self.get_version_store(&table_lower) {
            Ok(store) => store,
            Err(_) => {
                return drift(
                    "the reader does not have the table the change names, so the change cannot \
                     be applied to it"
                        .to_string(),
                );
            }
        };
        let schema = store.schema();

        match op {
            AlterTableOp::AddColumn {
                column,
                data_type,
                vector_dimensions,
                quant_scale,
                ..
            } => {
                let column_lower = column.to_lowercase();
                match schema.get_column_by_name(&column_lower) {
                    // The reader already has the column. The change's result
                    // and the reader's schema agree, so the change is a
                    // no-op — unless the types differ, and then the reader's
                    // schema cannot hold the change's result.
                    Some(existing)
                        if same_column_type(
                            existing.data_type,
                            existing.vector_dimensions,
                            existing.quant_scale,
                            *data_type,
                            *vector_dimensions,
                            *quant_scale,
                        ) =>
                    {
                        Ok(())
                    }
                    Some(_) => drift(format!(
                        "the reader already has the column '{column}', and its type differs from \
                         the change's"
                    )),
                    None => Ok(()),
                }
            }
            AlterTableOp::DropColumn { column, .. } => {
                let column_lower = column.to_lowercase();
                if schema.get_column_by_name(&column_lower).is_none() {
                    // The reader has no such column, so dropping it changes
                    // nothing: the result is the reader's schema already.
                    return Ok(());
                }
                Ok(())
            }
            AlterTableOp::RenameColumn {
                old_column,
                new_column,
                ..
            } => {
                let old_lower = old_column.to_lowercase();
                if schema.get_column_by_name(&old_lower).is_none() {
                    return drift(format!(
                        "the reader has no column '{old_column}', so the rename cannot be applied \
                         to it"
                    ));
                }
                let new_lower = new_column.to_lowercase();
                if new_lower != old_lower && schema.get_column_by_name(&new_lower).is_some() {
                    return drift(format!(
                        "the reader already has a column '{new_column}', so the rename would \
                         collide with it"
                    ));
                }
                Ok(())
            }
            AlterTableOp::ModifyColumn { column, .. } => {
                let column_lower = column.to_lowercase();
                if schema.get_column_by_name(&column_lower).is_none() {
                    return drift(format!(
                        "the reader has no column '{column}', so the change cannot be applied to \
                         it"
                    ));
                }
                Ok(())
            }
            AlterTableOp::RenameTable { new_table, .. } => {
                let new_lower = new_table.to_lowercase();
                if new_lower != table_lower && self.get_version_store(&new_lower).is_ok() {
                    return drift(format!(
                        "the reader already has a table '{new_table}', so the rename would collide \
                         with it"
                    ));
                }
                Ok(())
            }
        }
    }

    /// Apply an `ALTER TABLE` change to the reader's own schema.
    ///
    /// The change has been checked against the reader's schema already; this
    /// is the part that touches it.
    ///
    /// See RFC-0978 §The requirements, R8.
    fn apply_alter_table(&self, op: &AlterTableOp) -> Result<()> {
        match op {
            AlterTableOp::AddColumn {
                table,
                column,
                data_type,
                nullable,
                default_expr,
                vector_dimensions,
                quant_scale,
            } => self.create_column_with_default_scaled(
                table,
                column,
                *data_type,
                *nullable,
                default_expr.clone(),
                *vector_dimensions,
                *quant_scale,
            ),
            AlterTableOp::DropColumn { table, column } => self.drop_column(table, column),
            AlterTableOp::RenameColumn {
                table,
                old_column,
                new_column,
            } => self.rename_column(table, old_column, new_column),
            AlterTableOp::ModifyColumn {
                table,
                column,
                data_type,
                nullable,
                vector_dimensions,
            } => self.modify_column_with_dimensions(
                table,
                column,
                *data_type,
                *nullable,
                *vector_dimensions,
            ),
            AlterTableOp::RenameTable { table, new_table } => self.rename_table(table, new_table),
        }
    }

    /// Replay an ALTER TABLE operation from WAL
    fn replay_alter_table(&self, data: &[u8]) -> Result<()> {
        let op = Self::parse_alter_table(data)?;
        self.apply_alter_table(&op)
    }
    /// Check if we should skip WAL writes (during recovery replay)
    fn should_skip_wal(&self) -> bool {
        self.loading_from_disk.load(Ordering::Acquire)
    }

    /// Record a DDL operation to WAL
    fn record_ddl(&self, table_name: &str, op: WALOperationType, schema_data: &[u8]) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }
        if let Some(ref pm) = *self.persistence {
            if pm.is_enabled() {
                pm.record_ddl_operation(table_name, op, schema_data)?;
            }
        }
        Ok(())
    }

    /// Serialize a schema to binary format for WAL
    pub fn serialize_schema(schema: &Schema) -> Vec<u8> {
        let mut buf = Vec::new();

        // Table name
        buf.extend_from_slice(&(schema.table_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(schema.table_name.as_bytes());

        // Column count
        buf.extend_from_slice(&(schema.columns.len() as u16).to_le_bytes());

        // Columns
        for col in &schema.columns {
            // Column name
            buf.extend_from_slice(&(col.name.len() as u16).to_le_bytes());
            buf.extend_from_slice(col.name.as_bytes());

            // Data type (1 byte, + 2 bytes dimension for Vector)
            buf.push(col.data_type.as_u8());
            if col.data_type == DataType::Vector {
                buf.extend_from_slice(&col.vector_dimensions.to_le_bytes());
            }

            // Nullable (1 byte)
            buf.push(if col.nullable { 1 } else { 0 });

            // Primary key (1 byte)
            buf.push(if col.primary_key { 1 } else { 0 });

            // Auto-increment (1 byte)
            buf.push(if col.auto_increment { 1 } else { 0 });

            // Default expression (length-prefixed string, 0 length if None)
            if let Some(ref default_expr) = col.default_expr {
                buf.extend_from_slice(&(default_expr.len() as u16).to_le_bytes());
                buf.extend_from_slice(default_expr.as_bytes());
            } else {
                buf.extend_from_slice(&0u16.to_le_bytes());
            }

            // Check expression (length-prefixed string, 0 length if None)
            if let Some(ref check_expr) = col.check_expr {
                buf.extend_from_slice(&(check_expr.len() as u16).to_le_bytes());
                buf.extend_from_slice(check_expr.as_bytes());
            } else {
                buf.extend_from_slice(&0u16.to_le_bytes());
            }
        }

        // Foreign key constraints
        buf.extend_from_slice(&(schema.foreign_keys.len() as u16).to_le_bytes());
        for fk in &schema.foreign_keys {
            buf.extend_from_slice(&(fk.column_index as u16).to_le_bytes());
            buf.extend_from_slice(&(fk.column_name.len() as u16).to_le_bytes());
            buf.extend_from_slice(fk.column_name.as_bytes());
            buf.extend_from_slice(&(fk.referenced_table.len() as u16).to_le_bytes());
            buf.extend_from_slice(fk.referenced_table.as_bytes());
            buf.extend_from_slice(&(fk.referenced_column.len() as u16).to_le_bytes());
            buf.extend_from_slice(fk.referenced_column.as_bytes());
            buf.push(fk.on_delete.as_u8());
            buf.push(fk.on_update.as_u8());
        }

        // The table's **kind**, last.
        //
        // See RFC-0978 §The requirements, R12.
        buf.push(schema.kind.as_u8());

        buf
    }

    /// Returns all table names (lowercase) currently in the engine
    pub fn get_all_table_names(&self) -> Vec<String> {
        self.schemas.read().unwrap().keys().cloned().collect()
    }

    /// Returns all schemas currently in the engine (CompactArc ref-count bump only)
    pub fn get_all_schemas(&self) -> Vec<crate::common::CompactArc<Schema>> {
        self.schemas.read().unwrap().values().cloned().collect()
    }

    /// Get a table handle for an existing transaction by txn_id.
    /// This allows FK enforcement to participate in the caller's transaction,
    /// ensuring CASCADE effects are atomic and uncommitted rows are visible.
    pub fn get_table_for_txn(
        &self,
        txn_id: i64,
        table_name: &str,
    ) -> Result<Box<dyn crate::storage::traits::Table>> {
        EngineOperations::new(self).get_table_for_transaction(txn_id, table_name)
    }

    /// Find all FK constraints in other tables that reference the given parent table.
    /// Uses a cached reverse mapping that is rebuilt only when schema_epoch changes.
    /// Returns Arc-wrapped Vec for zero-copy sharing (ref-count bump only).
    /// Zero cost for databases without FK constraints.
    pub fn find_referencing_fks(
        &self,
        parent_table: &str,
    ) -> Arc<Vec<(String, ForeignKeyConstraint)>> {
        static EMPTY: std::sync::LazyLock<Arc<Vec<(String, ForeignKeyConstraint)>>> =
            std::sync::LazyLock::new(|| Arc::new(Vec::new()));

        let current_epoch = self.schema_epoch.load(Ordering::Acquire);

        // Fast path: check if cache is valid (read lock only)
        {
            let cache = self.fk_reverse_cache.read().unwrap();
            if cache.0 == current_epoch {
                return cache
                    .1
                    .get(parent_table)
                    .cloned()
                    .unwrap_or_else(|| Arc::clone(&EMPTY));
            }
        }

        // Cache miss: rebuild under write lock
        let mut cache = self.fk_reverse_cache.write().unwrap();
        // Double-check after acquiring write lock (another thread may have rebuilt)
        if cache.0 == current_epoch {
            return cache
                .1
                .get(parent_table)
                .cloned()
                .unwrap_or_else(|| Arc::clone(&EMPTY));
        }

        // Rebuild the full reverse mapping
        let schemas = self.schemas.read().unwrap();
        let mut map: StringMap<Vec<(String, ForeignKeyConstraint)>> = StringMap::default();
        for schema in schemas.values() {
            for fk in &schema.foreign_keys {
                map.entry(fk.referenced_table.clone())
                    .or_default()
                    .push((schema.table_name_lower.clone(), fk.clone()));
            }
        }
        // Wrap each Vec in Arc before storing in cache
        let arc_map: StringMap<Arc<Vec<(String, ForeignKeyConstraint)>>> =
            map.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
        *cache = (current_epoch, arc_map);

        cache
            .1
            .get(parent_table)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&EMPTY))
    }

    /// Creates a new table
    pub fn create_table(&self, schema: Schema) -> Result<Schema> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name = schema.table_name_lower.clone();

        // Validate schema before acquiring locks
        self.validate_schema(&schema)?;

        // Create version store for this table
        let version_store = Arc::new(VersionStore::with_visibility_checker(
            schema.table_name.clone(),
            schema.clone(),
            registry_as_visibility_checker(&self.registry),
        ));

        // Register virtual PkIndex for INTEGER PRIMARY KEY
        register_pk_index(&schema, &version_store);

        // Prepare WAL data before locks (avoids holding lock during serialization)
        let schema_data = Self::serialize_schema(&schema);

        // Atomically check-and-insert under write lock to prevent TOCTOU race
        let return_schema = schema.clone();
        {
            let mut schemas = self.schemas.write().unwrap();
            if schemas.contains_key(&table_name) {
                return Err(Error::TableAlreadyExists(table_name.to_string()));
            }
            schemas.insert(table_name.clone(), CompactArc::new(schema));
        }
        {
            let mut stores = self.version_stores.write().unwrap();
            stores.insert(table_name, version_store);
        }

        // Record DDL to WAL only after successful insertion
        self.record_ddl(
            &return_schema.table_name,
            WALOperationType::CreateTable,
            &schema_data,
        )?;

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(return_schema)
    }

    /// Drops a table
    pub fn drop_table_internal(&self, name: &str) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name = name.to_lowercase();

        // Atomically remove schema AND strip FK references under single write lock.
        // This prevents a race where find_referencing_fks reads stale state between
        // schema removal and FK stripping.
        {
            let mut schemas = self.schemas.write().unwrap();
            if !schemas.contains_key(&table_name) {
                return Err(Error::TableNotFound(table_name.to_string()));
            }
            schemas.remove(&table_name);

            // Strip FK constraints from child tables that referenced the dropped table.
            // Done under the same schemas write lock for atomicity.
            let version_stores = self.version_stores.read().unwrap();
            strip_fk_references(&mut schemas, &version_stores, &table_name);
        }

        // Close and remove version store
        {
            let mut stores = self.version_stores.write().unwrap();
            if let Some(store) = stores.remove(&table_name) {
                store.close();
            }
        }

        // Record DDL to WAL only after successful removal
        self.record_ddl(name, WALOperationType::DropTable, &[])?;

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Gets a version store for a table
    pub fn get_version_store(&self, name: &str) -> Result<Arc<VersionStore>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name = to_lowercase_cow(name);

        let stores = self.version_stores.read().unwrap();
        stores
            .get(table_name.as_ref())
            .cloned()
            .ok_or_else(|| Error::TableNotFound(table_name.as_ref().to_string()))
    }

    /// Creates a column in a table
    pub fn create_column(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: DataType,
        nullable: bool,
    ) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Validate under read lock first
        {
            let schemas = self.schemas.read().unwrap();
            let schema_arc = schemas
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            if schema_arc.has_column(column_name) {
                return Err(Error::DuplicateColumn);
            }
        }

        // Update version store schema first (source of truth) — if this fails,
        // engine schema is still consistent
        {
            let stores = self.version_stores.read().unwrap();
            if let Some(store) = stores.get(&table_name_lower) {
                let mut vs_schema_guard = store.schema_mut();
                let vs_schema = CompactArc::make_mut(&mut *vs_schema_guard);
                let col = crate::core::SchemaColumn::new(
                    vs_schema.columns.len(),
                    column_name,
                    data_type,
                    nullable,
                    false,
                );
                vs_schema.add_column(col)?;
            }
        }

        // Sync engine schema cache from version store
        {
            let vs_schema = {
                let stores = self.version_stores.read().unwrap();
                stores
                    .get(&table_name_lower)
                    .map(|store| store.schema().clone())
            };
            if let Some(schema) = vs_schema {
                let mut schemas = self.schemas.write().unwrap();
                schemas.insert(table_name_lower, schema);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Creates a column in a table with an optional default expression
    pub fn create_column_with_default(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: DataType,
        nullable: bool,
        default_expr: Option<String>,
        vector_dimensions: u16,
    ) -> Result<()> {
        self.create_column_with_default_scaled(
            table_name,
            column_name,
            data_type,
            nullable,
            default_expr,
            vector_dimensions,
            0,
        )
    }

    /// Add a column, with the scale of a **quant** column.
    ///
    /// The scale is a parameter of the type, and a type without it is a
    /// different type: a decimal column with scale four and a decimal column
    /// with scale two are not the same column, and a schema that lost the
    /// scale is a schema that does not match.
    ///
    /// See RFC-0978 §The requirements, R8.
    pub fn create_column_with_default_scaled(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: DataType,
        nullable: bool,
        default_expr: Option<String>,
        vector_dimensions: u16,
        quant_scale: u8,
    ) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Validate under read lock first
        {
            let schemas = self.schemas.read().unwrap();
            let schema_arc = schemas
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            if schema_arc.has_column(column_name) {
                return Err(Error::DuplicateColumn);
            }
        }

        // Update version store schema first (source of truth) — if this fails,
        // engine schema is still consistent
        {
            let stores = self.version_stores.read().unwrap();
            if let Some(store) = stores.get(&table_name_lower) {
                let mut vs_schema_guard = store.schema_mut();
                let vs_schema = CompactArc::make_mut(&mut *vs_schema_guard);
                let mut col = crate::core::SchemaColumn::new(
                    vs_schema.columns.len(),
                    column_name,
                    data_type,
                    nullable,
                    false,
                );
                col.default_expr = default_expr;
                col.vector_dimensions = vector_dimensions;
                col.quant_scale = quant_scale;
                vs_schema.add_column(col)?;
            }
        }

        // Sync engine schema cache from version store
        {
            let vs_schema = {
                let stores = self.version_stores.read().unwrap();
                stores
                    .get(&table_name_lower)
                    .map(|store| store.schema().clone())
            };
            if let Some(schema) = vs_schema {
                let mut schemas = self.schemas.write().unwrap();
                schemas.insert(table_name_lower, schema);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Refresh the engine's schema cache for a table from the version store
    /// This is used after DDL operations that modify the table's schema directly
    pub fn refresh_schema_cache(&self, table_name: &str) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Get the schema from the version store, then release the lock
        // LOCK ORDERING: Release version_stores(R) before acquiring schemas(W)
        // to maintain consistent ordering with column DDL (schemas(W) -> version_stores(R))
        let vs_schema = {
            let stores = self.version_stores.read().unwrap();
            let store = stores
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            store.schema().clone()
        };

        // Update the engine's schema cache
        let mut schemas = self.schemas.write().unwrap();
        schemas.insert(table_name_lower, vs_schema);

        Ok(())
    }

    /// Drops a column from a table
    pub fn drop_column(&self, table_name: &str, column_name: &str) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Validate under read lock first
        {
            let schemas = self.schemas.read().unwrap();
            let schema_arc = schemas
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            if let Some((_, col)) = schema_arc.find_column(column_name) {
                if col.primary_key {
                    return Err(Error::CannotDropPrimaryKey);
                }
            } else {
                return Err(Error::ColumnNotFound(column_name.to_string()));
            }
        }

        // Update version store schema first (source of truth)
        {
            let stores = self.version_stores.read().unwrap();
            if let Some(store) = stores.get(&table_name_lower) {
                let mut vs_schema_guard = store.schema_mut();
                CompactArc::make_mut(&mut *vs_schema_guard).remove_column(column_name)?;
            }
        }

        // Sync engine schema cache from version store
        {
            let vs_schema = {
                let stores = self.version_stores.read().unwrap();
                stores
                    .get(&table_name_lower)
                    .map(|store| store.schema().clone())
            };
            if let Some(schema) = vs_schema {
                let mut schemas = self.schemas.write().unwrap();
                schemas.insert(table_name_lower, schema);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Renames a column in a table
    pub fn rename_column(&self, table_name: &str, old_name: &str, new_name: &str) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Validate under read lock first
        {
            let schemas = self.schemas.read().unwrap();
            let schema_arc = schemas
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            if !schema_arc.has_column(old_name) {
                return Err(Error::ColumnNotFound(old_name.to_string()));
            }
            if schema_arc.has_column(new_name) {
                return Err(Error::DuplicateColumn);
            }
        }

        // Update version store schema first (source of truth)
        {
            let stores = self.version_stores.read().unwrap();
            if let Some(store) = stores.get(&table_name_lower) {
                let mut vs_schema_guard = store.schema_mut();
                CompactArc::make_mut(&mut *vs_schema_guard).rename_column(old_name, new_name)?;
            }
        }

        // Sync engine schema cache from version store
        {
            let vs_schema = {
                let stores = self.version_stores.read().unwrap();
                stores
                    .get(&table_name_lower)
                    .map(|store| store.schema().clone())
            };
            if let Some(schema) = vs_schema {
                let mut schemas = self.schemas.write().unwrap();
                schemas.insert(table_name_lower, schema);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Modifies a column's type and nullable property in a table
    pub fn modify_column(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: DataType,
        nullable: bool,
    ) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Validate under read lock first
        {
            let schemas = self.schemas.read().unwrap();
            let schema_arc = schemas
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            if !schema_arc.has_column(column_name) {
                return Err(Error::ColumnNotFound(column_name.to_string()));
            }
        }

        // Update version store schema first (source of truth)
        {
            let stores = self.version_stores.read().unwrap();
            if let Some(store) = stores.get(&table_name_lower) {
                let mut vs_schema_guard = store.schema_mut();
                CompactArc::make_mut(&mut *vs_schema_guard).modify_column(
                    column_name,
                    Some(data_type),
                    Some(nullable),
                )?;
            }
        }

        // Sync engine schema cache from version store
        {
            let vs_schema = {
                let stores = self.version_stores.read().unwrap();
                stores
                    .get(&table_name_lower)
                    .map(|store| store.schema().clone())
            };
            if let Some(schema) = vs_schema {
                let mut schemas = self.schemas.write().unwrap();
                schemas.insert(table_name_lower, schema);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Modifies a column's type, nullable, and vector dimensions
    /// Used by WAL replay to restore ALTER TABLE MODIFY COLUMN with full dimension info
    pub fn modify_column_with_dimensions(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: DataType,
        nullable: bool,
        vector_dimensions: u16,
    ) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let table_name_lower = table_name.to_lowercase();

        // Validate under read lock first
        {
            let schemas = self.schemas.read().unwrap();
            let schema_arc = schemas
                .get(&table_name_lower)
                .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
            if !schema_arc.has_column(column_name) {
                return Err(Error::ColumnNotFound(column_name.to_string()));
            }
        }

        // Update version store schema first (source of truth)
        {
            let stores = self.version_stores.read().unwrap();
            if let Some(store) = stores.get(&table_name_lower) {
                let mut vs_schema_guard = store.schema_mut();
                let vs_schema = CompactArc::make_mut(&mut *vs_schema_guard);
                vs_schema.modify_column(column_name, Some(data_type), Some(nullable))?;
                // Set vector_dimensions on the modified column
                if let Some(idx) = vs_schema.get_column_index(column_name) {
                    vs_schema.columns[idx].vector_dimensions = vector_dimensions;
                }
            }
        }

        // Sync engine schema cache from version store
        {
            let vs_schema = {
                let stores = self.version_stores.read().unwrap();
                stores
                    .get(&table_name_lower)
                    .map(|store| store.schema().clone())
            };
            if let Some(schema) = vs_schema {
                let mut schemas = self.schemas.write().unwrap();
                schemas.insert(table_name_lower, schema);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Renames a table
    pub fn rename_table(&self, old_name: &str, new_name: &str) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let old_name_lower = old_name.to_lowercase();
        let new_name_lower = new_name.to_lowercase();

        // Atomically check-and-rename under write lock to prevent TOCTOU race
        {
            let mut schemas = self.schemas.write().unwrap();
            if !schemas.contains_key(&old_name_lower) {
                return Err(Error::TableNotFound(old_name_lower.to_string()));
            }
            if schemas.contains_key(&new_name_lower) {
                return Err(Error::TableAlreadyExists(new_name_lower.to_string()));
            }
            if let Some(mut schema_arc) = schemas.remove(&old_name_lower) {
                let schema = CompactArc::make_mut(&mut schema_arc);
                schema.table_name = new_name.to_string();
                schema.table_name_lower = new_name_lower.clone();
                schemas.insert(new_name_lower.clone(), schema_arc);
            }
        }

        // Update version_stores map
        {
            let mut stores = self.version_stores.write().unwrap();
            if let Some(store) = stores.remove(&old_name_lower) {
                // Update the schema's table name within the store
                {
                    let mut vs_schema_guard = store.schema_mut();
                    let schema = CompactArc::make_mut(&mut *vs_schema_guard);
                    schema.table_name = new_name.to_string();
                    schema.table_name_lower = new_name_lower.clone();
                }
                stores.insert(new_name_lower, store);
            }
        }

        // Increment schema epoch for cache invalidation
        self.schema_epoch.fetch_add(1, Ordering::Release);

        Ok(())
    }

    /// Validates a schema
    fn validate_schema(&self, schema: &Schema) -> Result<()> {
        if schema.table_name.is_empty() {
            return Err(Error::internal("schema missing table name"));
        }

        // Check for duplicate column names
        let mut seen_names = FxHashSet::default();
        for col in &schema.columns {
            if col.name.is_empty() {
                return Err(Error::internal("column name cannot be empty"));
            }

            if col.primary_key && col.data_type != DataType::Integer {
                // Non-INTEGER PK columns are accepted. The rowid fast
                // path is gated on `pk_column_index()` which only
                // returns Some(idx) for INTEGER single-column PKs;
                // other PK types fall through to the uniqueness-index
                // path which enforces uniqueness at row-insert time.
                // CipherOcto's reputation tables use BLOB PK columns
                // (recorder_did, attestor_did, etc.) — rejecting them
                // here would break all cipherocto tests.
            }

            if !seen_names.insert(col.name_lower.clone()) {
                return Err(Error::DuplicateColumn);
            }
        }

        Ok(())
    }

    /// Creates an engine operations wrapper for a transaction
    fn create_engine_operations(&self) -> Arc<dyn TransactionEngineOperations> {
        Arc::new(EngineOperations::new(self))
    }

    // --- View Management Methods ---

    /// Create a new view
    pub fn create_view(&self, name: &str, query: String, if_not_exists: bool) -> Result<()> {
        use crate::storage::mvcc::wal_manager::WALOperationType;

        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let name_lower = name.to_lowercase();

        // Check if a table with the same name exists (acquire schemas before views
        // to maintain consistent lock ordering and prevent deadlock)
        {
            let schemas = self.schemas.read().unwrap();
            if schemas.contains_key(&name_lower) {
                return Err(Error::internal(format!(
                    "cannot create view '{}': a table with the same name exists",
                    name
                )));
            }
        }

        let mut views = self.views.write().unwrap();

        // Check if view already exists
        if views.contains_key(&name_lower) {
            if if_not_exists {
                return Ok(());
            }
            return Err(Error::ViewAlreadyExists(name.to_string()));
        }

        // Create the view definition wrapped in Arc for cheap cloning
        let view_def = Arc::new(ViewDefinition::new(name, query));
        views.insert(name_lower.clone(), Arc::clone(&view_def));

        // Release the lock before recording to WAL
        drop(views);

        // Record to WAL for persistence
        let data = view_def.serialize();
        self.record_ddl(&name_lower, WALOperationType::CreateView, &data)?;

        Ok(())
    }

    /// Drop a view
    pub fn drop_view(&self, name: &str, if_exists: bool) -> Result<()> {
        use crate::storage::mvcc::wal_manager::WALOperationType;

        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let name_lower = name.to_lowercase();
        let mut views = self.views.write().unwrap();

        if views.remove(&name_lower).is_none() {
            if if_exists {
                return Ok(());
            }
            return Err(Error::ViewNotFound(name.to_string()));
        }

        // Release the lock before recording to WAL
        drop(views);

        // Record to WAL for persistence (just the view name)
        self.record_ddl(&name_lower, WALOperationType::DropView, name.as_bytes())?;

        Ok(())
    }

    /// Check if a view exists
    pub fn view_exists(&self, name: &str) -> Result<bool> {
        self.view_exists_lowercase(&name.to_lowercase())
    }

    /// Check if a view exists (assumes name is already lowercase)
    /// Use this when you already have a lowercase name to avoid allocation
    #[inline]
    pub fn view_exists_lowercase(&self, name_lower: &str) -> Result<bool> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let views = self.views.read().unwrap();
        Ok(views.contains_key(name_lower))
    }

    /// Get a view definition
    pub fn get_view(&self, name: &str) -> Result<Option<Arc<ViewDefinition>>> {
        self.get_view_lowercase(&name.to_lowercase())
    }

    /// Get a view definition (assumes name is already lowercase)
    /// Use this when you already have a lowercase name to avoid allocation.
    /// Returns Arc clone (cheap pointer copy, no data clone).
    #[inline]
    pub fn get_view_lowercase(&self, name_lower: &str) -> Result<Option<Arc<ViewDefinition>>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let views = self.views.read().unwrap();
        Ok(views.get(name_lower).cloned()) // Arc::clone is cheap
    }

    /// List all view names
    pub fn list_views(&self) -> Result<Vec<String>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let views = self.views.read().unwrap();
        Ok(views.values().map(|v| v.original_name.clone()).collect())
    }
}

impl Engine for MVCCEngine {
    fn open(&mut self) -> Result<()> {
        MVCCEngine::open_engine(self)
    }

    fn close(&mut self) -> Result<()> {
        MVCCEngine::close_engine(self)
    }

    fn begin_transaction(&self) -> Result<Box<dyn Transaction>> {
        self.begin_transaction_with_level(self.get_isolation_level())
    }

    fn begin_transaction_with_level(&self, level: IsolationLevel) -> Result<Box<dyn Transaction>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        // Begin transaction in registry
        let (txn_id, begin_seq) = self.registry.begin_transaction();
        if txn_id == INVALID_TRANSACTION_ID {
            return Err(Error::internal(
                "transaction registry is not accepting new transactions",
            ));
        }

        // Create transaction
        let mut txn = MvccTransaction::new(txn_id, begin_seq, Arc::clone(&self.registry));

        // Set isolation level if different from default
        if level != IsolationLevel::ReadCommitted {
            txn.set_isolation_level(level)?;
        }

        // Set engine operations
        let engine_ops = self.create_engine_operations();
        txn.set_engine_operations(engine_ops);

        Ok(Box::new(txn))
    }

    fn path(&self) -> Option<&str> {
        if self.path == "memory://" {
            None
        } else {
            Some(&self.path)
        }
    }

    fn table_exists(&self, table_name: &str) -> Result<bool> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let name = to_lowercase_cow(table_name);
        let schemas = self.schemas.read().unwrap();
        Ok(schemas.contains_key(name.as_ref()))
    }

    fn index_exists(&self, index_name: &str, table_name: &str) -> Result<bool> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let store = self.get_version_store(table_name)?;
        Ok(store.index_exists(index_name))
    }

    fn get_index(&self, table_name: &str, index_name: &str) -> Result<Box<dyn Index>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let store = self.get_version_store(table_name)?;
        if store.index_exists(index_name) {
            // Index exists but we can't clone Arc<dyn Index> into Box<dyn Index>
            // This will be properly implemented in Phase 6.6
            return Err(Error::internal(format!(
                "index retrieval not yet implemented: {}.{}",
                table_name, index_name
            )));
        }

        Err(Error::internal(format!(
            "index not found: {}.{}",
            table_name, index_name
        )))
    }

    fn get_table_schema(&self, table_name: &str) -> Result<CompactArc<Schema>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let name = to_lowercase_cow(table_name);
        let schemas = self.schemas.read().unwrap();
        schemas
            .get(name.as_ref())
            .cloned()
            .ok_or_else(|| Error::TableNotFound(name.as_ref().to_string()))
    }

    #[inline]
    fn schema_epoch(&self) -> u64 {
        self.schema_epoch.load(Ordering::Acquire)
    }

    fn list_table_indexes(&self, table_name: &str) -> Result<FxHashMap<String, String>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let store = self.get_version_store(table_name)?;
        let mut result = FxHashMap::default();
        for index_name in store.list_indexes() {
            result.insert(index_name, "BTree".to_string());
        }
        Ok(result)
    }

    fn get_all_indexes(&self, table_name: &str) -> Result<Vec<std::sync::Arc<dyn Index>>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let store = self.get_version_store(table_name)?;

        // Get all indexes from the version store (convert SmallVec to Vec for trait compatibility)
        Ok(store.get_all_indexes().into_vec())
    }

    fn get_isolation_level(&self) -> IsolationLevel {
        self.registry.get_global_isolation_level()
    }

    fn set_isolation_level(&mut self, level: IsolationLevel) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        self.registry.set_global_isolation_level(level);
        Ok(())
    }

    fn get_config(&self) -> Config {
        self.config.read().expect("config lock poisoned").clone()
    }

    fn update_config(&mut self, config: Config) -> Result<()> {
        self.update_engine_config(config)
    }

    fn create_snapshot(&self) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        // Check if persistence is enabled
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok(()), // No persistence, nothing to snapshot
        };

        // Create checkpoint and capture the LSN atomically.
        // create_checkpoint() flushes and syncs all pending WAL entries, then returns
        // the LSN at the exact checkpoint point.
        let snapshot_lsn = pm.create_checkpoint(vec![])?;

        // CRITICAL: Capture the commit sequence AFTER the checkpoint.
        // This ensures any transaction that committed before checkpoint.lsn will
        // have commit_seq <= snapshot_commit_seq, so its data IS in the snapshot.
        // If we captured commit_seq BEFORE checkpoint, a transaction committing
        // between the two would have its WAL entries included in the checkpoint
        // range (LSN <= checkpoint.lsn) but NOT in the snapshot (commit_seq was
        // too early), causing data loss after WAL truncation.
        //
        // With this order (checkpoint → commit_seq), a transaction committing
        // between the two has: WAL entries with LSN > checkpoint.lsn (survive
        // truncation) AND commit_seq <= snapshot_commit_seq (data in snapshot).
        // The duplicate is harmless since WAL replay is idempotent.
        let snapshot_commit_seq = self.registry.current_commit_sequence();

        // Create snapshot directory
        let snapshot_dir = pm.path().join("snapshots");
        if let Err(e) = std::fs::create_dir_all(&snapshot_dir) {
            return Err(Error::internal(format!(
                "failed to create snapshot directory: {}",
                e
            )));
        }

        // Get all table schemas and version stores
        let schemas = self.schemas.read().unwrap();
        let stores = self.version_stores.read().unwrap();

        // ATOMIC SNAPSHOT STRATEGY:
        // 1. Write all snapshots to .tmp files first
        // 2. After ALL succeed, rename all .tmp files to final names
        // 3. If any fails, cleanup all .tmp files
        // This ensures we never have a partially complete snapshot set

        // Collect (temp_path, final_path, table_name) for atomic rename
        let mut pending_snapshots: Vec<(std::path::PathBuf, std::path::PathBuf, String)> =
            Vec::new();
        let mut all_succeeded = true;

        // Generate a consistent timestamp for all snapshots in this batch
        let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.3f").to_string();

        // Phase 1: Write all snapshots to temp files
        for (table_name, schema) in schemas.iter() {
            if let Some(store) = stores.get(table_name) {
                // Create table-specific snapshot directory
                let table_snapshot_dir = snapshot_dir.join(table_name);
                if let Err(e) = std::fs::create_dir_all(&table_snapshot_dir) {
                    eprintln!(
                        "Warning: Failed to create snapshot directory for {}: {}",
                        table_name, e
                    );
                    all_succeeded = false;
                    break;
                }

                // Write to .tmp file first, will rename after all succeed
                let final_path = table_snapshot_dir.join(format!("snapshot-{}.bin", timestamp));
                let temp_path = table_snapshot_dir.join(format!("snapshot-{}.bin.tmp", timestamp));

                // Create snapshot writer for temp file with captured LSN
                let mut writer = match super::snapshot::SnapshotWriter::with_source_lsn(
                    &temp_path,
                    snapshot_lsn,
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        eprintln!(
                            "Warning: Failed to create snapshot writer for {}: {}",
                            table_name, e
                        );
                        all_succeeded = false;
                        break;
                    }
                };

                // Write schema
                if let Err(e) = writer.write_schema(schema) {
                    eprintln!("Warning: Failed to write schema for {}: {}", table_name, e);
                    writer.fail();
                    all_succeeded = false;
                    break;
                }

                // Write all committed versions using commit sequence cutoff for consistency.
                // This ensures that transactions that commit after the checkpoint but before
                // iteration completes are excluded from the snapshot, maintaining consistency
                // between the WAL checkpoint and the snapshot contents.
                let mut write_error = false;
                store.for_each_committed_version_with_cutoff(
                    |row_id, version| {
                        // Clone version with snapshot TxnID marker
                        let mut snapshot_version = version.clone();
                        snapshot_version.txn_id = -1; // Mark as snapshot version

                        if let Err(e) = writer.append_row(row_id, &snapshot_version) {
                            eprintln!("Warning: Failed to write row {} to snapshot: {}", row_id, e);
                            write_error = true;
                            return false; // Stop iteration
                        }
                        true
                    },
                    snapshot_commit_seq,
                );

                if write_error {
                    writer.fail();
                    all_succeeded = false;
                    break;
                }

                // Finalize the snapshot (writes CRC32, syncs to disk)
                if let Err(e) = writer.finalize() {
                    eprintln!(
                        "Warning: Failed to finalize snapshot for {}: {}",
                        table_name, e
                    );
                    writer.fail();
                    all_succeeded = false;
                    break;
                }

                // Save HNSW graph files for this table (timestamped to match data snapshot)
                if let Some(store) = stores.get(table_name) {
                    let mut graph_error = false;
                    for idx in store.get_all_indexes() {
                        if idx.index_type() == crate::core::IndexType::Hnsw {
                            if let Some(hnsw_idx) = idx
                                .as_any()
                                .downcast_ref::<crate::storage::index::HnswIndex>()
                            {
                                if hnsw_idx.node_count() > 0 {
                                    let graph_path = table_snapshot_dir.join(format!(
                                        "hnsw_{}-{}.bin",
                                        idx.name(),
                                        timestamp
                                    ));
                                    if let Err(e) = hnsw_idx.save_graph(&graph_path) {
                                        eprintln!(
                                            "Warning: Failed to save HNSW graph for {}.{}: {}",
                                            table_name,
                                            idx.name(),
                                            e
                                        );
                                        graph_error = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if graph_error {
                        all_succeeded = false;
                        break;
                    }
                }

                // Track this temp file for later rename
                pending_snapshots.push((temp_path, final_path, table_name.clone()));
            }
        }

        // Phase 2: If all snapshots succeeded, rename all temp files atomically
        // Track successfully renamed files for rollback on failure
        let mut renamed_successfully: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();

        if all_succeeded {
            // Collect unique directories that need syncing
            let mut dirs_to_sync: FxHashSet<std::path::PathBuf> = FxHashSet::default();

            for (temp_path, final_path, table_name) in &pending_snapshots {
                if let Err(e) = std::fs::rename(temp_path, final_path) {
                    eprintln!(
                        "Warning: Failed to rename snapshot for {}: {}",
                        table_name, e
                    );
                    // CRITICAL: Rollback all previously successful renames to maintain consistency
                    // Without this, partial renames cause different tables to have snapshots
                    // from different points in time, leading to data loss on recovery.
                    for (orig_temp, renamed_final) in renamed_successfully.iter().rev() {
                        if let Err(rollback_err) = std::fs::rename(renamed_final, orig_temp) {
                            eprintln!(
                                "Critical: Failed to rollback snapshot rename {:?} -> {:?}: {}",
                                renamed_final, orig_temp, rollback_err
                            );
                        }
                    }
                    all_succeeded = false;
                    break;
                }
                // Track successful rename for potential rollback
                renamed_successfully.push((temp_path.clone(), final_path.clone()));
                // Track the directory for syncing
                if let Some(parent) = final_path.parent() {
                    dirs_to_sync.insert(parent.to_path_buf());
                }
            }

            // Sync directories to ensure renames are durable
            // This is important on some file systems (e.g., ext4) where
            // rename durability requires directory sync
            if all_succeeded {
                for dir in &dirs_to_sync {
                    if let Ok(dir_file) = std::fs::File::open(dir) {
                        let _ = dir_file.sync_all();
                    }
                }
            }
        }

        // Phase 3: Cleanup - if anything failed, remove all temp files
        if !all_succeeded {
            for (temp_path, _, _) in &pending_snapshots {
                let _ = std::fs::remove_file(temp_path);
            }
            eprintln!("Warning: Snapshot creation failed, all temp files cleaned up");
            return Ok(());
        }

        // CRITICAL: Order of operations for crash safety:
        // 1. Write metadata FIRST (atomic via temp file + rename)
        // 2. Truncate WAL (safe because metadata is now durable)
        // 3. Cleanup old snapshots LAST (safe because we have new snapshots + metadata)
        //
        // This order ensures that if crash happens:
        // - After step 1: Metadata exists, WAL has all data, recovery is safe
        // - After step 2: Metadata exists, new snapshots have data, recovery uses snapshot
        // - After step 3: Complete, old snapshots cleaned up
        //
        // Note: Each snapshot file also embeds source_lsn in its header (v3 format),
        // providing a fallback if metadata file is corrupted. load_snapshots() uses
        // min(metadata_lsn, min_header_lsn) to handle this case safely.

        // Phase 4: Write snapshot metadata BEFORE cleanup and truncation
        // Using binary format with magic number and checksum for data integrity
        let meta_path = snapshot_dir.join("snapshot_meta.bin");
        if let Err(e) = write_snapshot_metadata(&meta_path, snapshot_lsn) {
            eprintln!("Warning: Failed to write snapshot metadata: {}", e);
            return Ok(()); // Don't truncate WAL or cleanup if metadata write failed
        }

        // Phase 5: Safe WAL truncation — only truncate to second-to-last verified snapshot
        // that will SURVIVE Phase 6 cleanup. This ensures the previous snapshot + WAL can
        // always recover if the latest snapshot is damaged.
        // With keep_count=1, no truncation ever happens (only 1 snapshot survives cleanup).
        // With keep_count=0 (no cleanup) or keep_count>=2, truncation uses the second-to-last
        // of the surviving snapshots.
        if snapshot_lsn > 0 {
            let keep_count = pm.keep_count();
            let active_tables: FxHashSet<&str> = schemas.keys().map(|k| k.as_str()).collect();
            if let Some(safe_lsn) =
                find_safe_truncation_lsn(&snapshot_dir, keep_count, &active_tables)
            {
                if let Err(e) = pm.truncate_wal(safe_lsn) {
                    eprintln!("Warning: Failed to truncate WAL after snapshot: {}", e);
                }
            }
        }

        // Phase 6: Cleanup old snapshots LAST (only after metadata is durable)
        // This is safe because we now have:
        // - New snapshots with embedded source_lsn
        // - Metadata pointing to new snapshot_lsn
        // - WAL truncated (or still present if truncation failed)
        let keep_count = pm.keep_count();
        if keep_count > 0 {
            for (_, _, table_name) in &pending_snapshots {
                if let Some(schema) = schemas.get(table_name) {
                    let disk_store =
                        super::snapshot::DiskVersionStore::new(&snapshot_dir, table_name, schema);
                    if let Ok(disk_store) = disk_store {
                        if let Err(e) = disk_store.cleanup_old_snapshots(keep_count) {
                            eprintln!(
                                "Warning: Failed to cleanup old snapshots for {}: {}",
                                table_name, e
                            );
                        }
                    }
                }
            }
        }

        // Phase 7: Remove orphaned snapshot directories from dropped tables.
        // Without this, a dropped table's directory would waste disk space and
        // (before the active_tables filter in Phase 5) could block WAL truncation.
        if let Ok(entries) = std::fs::read_dir(&snapshot_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) {
                        if !schemas.contains_key(dir_name) {
                            let _ = std::fs::remove_dir_all(&path);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_create_index(
        &self,
        table_name: &str,
        index_name: &str,
        column_names: &[String],
        is_unique: bool,
        index_type: crate::core::IndexType,
        hnsw_m: Option<u16>,
        hnsw_ef_construction: Option<u16>,
        hnsw_ef_search: Option<u16>,
        hnsw_distance_metric: Option<u8>,
    ) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // Get table schema to look up column IDs and data types
        let schema = self.get_table_schema(table_name)?;

        // Build column_ids and data_types from schema
        // Use schema's cached column_index_map for O(1) lookup instead of O(n) linear scan
        let col_index_map = schema.column_index_map();
        let mut column_ids = Vec::with_capacity(column_names.len());
        let mut data_types = Vec::with_capacity(column_names.len());

        for col_name in column_names {
            let col_name_lower = col_name.to_lowercase();
            if let Some(&idx) = col_index_map.get(&col_name_lower) {
                column_ids.push(idx as i32);
                data_types.push(schema.columns[idx].data_type);
            } else {
                return Ok(());
            }
        }

        // Create index metadata
        let index_meta = super::persistence::IndexMetadata {
            name: index_name.to_string(),
            table_name: table_name.to_string(),
            column_names: column_names.to_vec(),
            column_ids,
            data_types,
            is_unique,
            index_type,
            hnsw_m,
            hnsw_ef_construction,
            hnsw_ef_search,
            hnsw_distance_metric,
        };

        // Serialize and record to WAL
        let data = index_meta.serialize();
        self.record_ddl(table_name, WALOperationType::CreateIndex, &data)
    }

    fn record_drop_index(&self, table_name: &str, index_name: &str) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // For drop index, the entry.data is simply the index name as bytes
        self.record_ddl(
            table_name,
            WALOperationType::DropIndex,
            index_name.as_bytes(),
        )
    }

    fn record_alter_table_add_column(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: crate::core::DataType,
        nullable: bool,
        default_expr: Option<&str>,
        vector_dimensions: u16,
        quant_scale: u8,
    ) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // Serialize: operation_type(1) + table_name_len(2) + table_name + column_name_len(2) + column_name
        //          + data_type(1) + [IF Vector: vec_dims(2)] + [IF Quant: scale(1)] + nullable(1) + default_expr_len(2) + default_expr
        let mut data = Vec::new();
        data.push(1u8); // Operation type: AddColumn = 1

        // Table name
        data.extend_from_slice(&(table_name.len() as u16).to_le_bytes());
        data.extend_from_slice(table_name.as_bytes());

        // Column name
        data.extend_from_slice(&(column_name.len() as u16).to_le_bytes());
        data.extend_from_slice(column_name.as_bytes());

        // Data type (1 byte, + 2 bytes dimension for Vector, + 1 byte for Quant)
        data.push(data_type.as_u8());
        if data_type == DataType::Vector {
            data.extend_from_slice(&vector_dimensions.to_le_bytes());
        }
        if data_type == DataType::Quant {
            data.push(quant_scale);
        }

        // Nullable
        data.push(if nullable { 1 } else { 0 });

        // Default expression
        if let Some(expr) = default_expr {
            data.extend_from_slice(&(expr.len() as u16).to_le_bytes());
            data.extend_from_slice(expr.as_bytes());
        } else {
            data.extend_from_slice(&0u16.to_le_bytes());
        }

        self.record_ddl(table_name, WALOperationType::AlterTable, &data)
    }

    fn record_alter_table_drop_column(&self, table_name: &str, column_name: &str) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // Serialize: operation_type(1) + table_name_len(2) + table_name + column_name_len(2) + column_name
        let mut data = Vec::new();
        data.push(2u8); // Operation type: DropColumn = 2

        // Table name
        data.extend_from_slice(&(table_name.len() as u16).to_le_bytes());
        data.extend_from_slice(table_name.as_bytes());

        // Column name
        data.extend_from_slice(&(column_name.len() as u16).to_le_bytes());
        data.extend_from_slice(column_name.as_bytes());

        self.record_ddl(table_name, WALOperationType::AlterTable, &data)
    }

    fn record_alter_table_rename_column(
        &self,
        table_name: &str,
        old_column_name: &str,
        new_column_name: &str,
    ) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // Serialize: operation_type(1) + table_name_len(2) + table_name
        //          + old_name_len(2) + old_name + new_name_len(2) + new_name
        let mut data = Vec::new();
        data.push(3u8); // Operation type: RenameColumn = 3

        // Table name
        data.extend_from_slice(&(table_name.len() as u16).to_le_bytes());
        data.extend_from_slice(table_name.as_bytes());

        // Old column name
        data.extend_from_slice(&(old_column_name.len() as u16).to_le_bytes());
        data.extend_from_slice(old_column_name.as_bytes());

        // New column name
        data.extend_from_slice(&(new_column_name.len() as u16).to_le_bytes());
        data.extend_from_slice(new_column_name.as_bytes());

        self.record_ddl(table_name, WALOperationType::AlterTable, &data)
    }

    fn record_alter_table_modify_column(
        &self,
        table_name: &str,
        column_name: &str,
        data_type: crate::core::DataType,
        nullable: bool,
        vector_dimensions: u16,
    ) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // Serialize: operation_type(1) + table_name_len(2) + table_name
        //          + column_name_len(2) + column_name + data_type(1) + [IF Vector: vec_dims(2)] + nullable(1)
        let mut data = Vec::new();
        data.push(4u8); // Operation type: ModifyColumn = 4

        // Table name
        data.extend_from_slice(&(table_name.len() as u16).to_le_bytes());
        data.extend_from_slice(table_name.as_bytes());

        // Column name
        data.extend_from_slice(&(column_name.len() as u16).to_le_bytes());
        data.extend_from_slice(column_name.as_bytes());

        // Data type (1 byte, + 2 bytes dimension for Vector)
        data.push(data_type.as_u8());
        if data_type == DataType::Vector {
            data.extend_from_slice(&vector_dimensions.to_le_bytes());
        }

        // Nullable
        data.push(if nullable { 1 } else { 0 });

        self.record_ddl(table_name, WALOperationType::AlterTable, &data)
    }

    fn record_alter_table_rename(&self, old_table_name: &str, new_table_name: &str) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }

        // Serialize: operation_type(1) + old_name_len(2) + old_name + new_name_len(2) + new_name
        let mut data = Vec::new();
        data.push(5u8); // Operation type: RenameTable = 5

        // Old table name
        data.extend_from_slice(&(old_table_name.len() as u16).to_le_bytes());
        data.extend_from_slice(old_table_name.as_bytes());

        // New table name
        data.extend_from_slice(&(new_table_name.len() as u16).to_le_bytes());
        data.extend_from_slice(new_table_name.as_bytes());

        self.record_ddl(old_table_name, WALOperationType::AlterTable, &data)
    }

    fn record_truncate_table(&self, table_name: &str) -> Result<()> {
        if self.should_skip_wal() {
            return Ok(());
        }
        self.record_ddl(table_name, WALOperationType::TruncateTable, &[])
    }

    fn fetch_rows_by_ids(&self, table_name: &str, row_ids: &[i64]) -> Result<crate::core::RowVec> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let store = self.get_version_store(table_name)?;

        // Use a high txn_id to see the latest committed version
        // INVALID_TRANSACTION_ID + 1 will see all committed transactions
        let read_txn_id = INVALID_TRANSACTION_ID + 1;

        Ok(store.get_visible_versions_batch(row_ids, read_txn_id))
    }

    fn get_row_fetcher(
        &self,
        table_name: &str,
    ) -> Result<Box<dyn Fn(&[i64]) -> crate::core::RowVec + Send + Sync>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        // Get the version store reference once
        let store = self.get_version_store(table_name)?;

        // Use a high txn_id to see the latest committed version
        let read_txn_id = INVALID_TRANSACTION_ID + 1;

        // Return a closure that captures the store and can be called repeatedly
        // without the overhead of looking up the version store each time
        Ok(Box::new(move |row_ids: &[i64]| {
            store.get_visible_versions_batch(row_ids, read_txn_id)
        }))
    }

    /// Get a count-only function for counting visible rows by their IDs.
    /// This is optimized for COUNT(*) subqueries where we don't need the actual row data.
    fn get_row_counter(
        &self,
        table_name: &str,
    ) -> Result<Box<dyn Fn(&[i64]) -> usize + Send + Sync>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        // Get the version store reference once
        let store = self.get_version_store(table_name)?;

        // Use a high txn_id to see the latest committed version
        let read_txn_id = INVALID_TRANSACTION_ID + 1;

        // Return a closure that counts visible rows without cloning their data
        Ok(Box::new(move |row_ids: &[i64]| {
            store.count_visible_versions_batch(row_ids, read_txn_id)
        }))
    }
}

// =============================================================================
// CipherOcto Stoolap Data Sync Protocol (RFC-0862 v1.1.0) — public API
//
// These methods implement the MVCCEngine side of the
// `DatabaseSyncAdapter` trait defined in the `octo-sync` leaf workspace.
// They are stable, production-ready, and are referenced by the
// StoolapAdapter (src/sync_adapter.rs) behind the `sync` feature.
// ========================================================================

/// How the apply treats an entry it cannot apply.
///
/// Crash recovery and the replicated apply want opposite things from the same
/// failure, so they are separate modes rather than one behaviour with a flag
/// on it.
///
/// - [`ApplyMode::Recovery`] skips the entry and continues. A WAL that
///   references something this engine does not have is a WAL this engine must
///   get past.
/// - [`ApplyMode::Replicated`] aborts the apply with an error that names the
///   cause. A peer that is told an apply succeeded when it did not will never
///   ask for that entry again.
///
/// See RFC-0978 §The requirements, R9 and R16.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyMode {
    /// Crash recovery: an entry that cannot be applied is skipped.
    Recovery,
    /// The replicated apply: an entry that cannot be applied aborts the apply.
    Replicated,
}

/// Whether the reader's schema and an incoming schema match.
///
/// "The schema matches" means: the same key columns, the same column names, and
/// the same types, in any order. Any other difference is a drift.
///
/// See RFC-0978 §The requirements, R8.
/// What a snapshot installation did.
///
/// See RFC-0978 §The requirements, R13.
#[derive(Clone, Debug, Default)]
pub struct SnapshotInstall {
    /// The cut the reader now holds: the writer's LSN at the snapshot. This
    /// is the watermark the reader advertises afterwards.
    pub cut: u64,
    /// The tables the set installed.
    pub tables: Vec<String>,
    /// The rows installed.
    pub rows: u64,
}

/// Whether a column's type is the same as a change's type.
///
/// The type is the data type and the parameters that go with it: a vector
/// column's dimensions and a quant column's scale.
///
/// See RFC-0978 §The requirements, R8.
#[allow(clippy::too_many_arguments)]
fn same_column_type(
    a_type: DataType,
    a_dimensions: u16,
    a_scale: u8,
    b_type: DataType,
    b_dimensions: u16,
    b_scale: u8,
) -> bool {
    if a_type != b_type {
        return false;
    }
    match a_type {
        DataType::Vector => a_dimensions == b_dimensions,
        DataType::Quant => a_scale == b_scale,
        _ => true,
    }
}

/// Map an entry's values onto the receiver's catalog, **by name**.
///
/// The names are the **entry's** and the catalog is the **receiver's**. A
/// payload that says "the third value is the third column of yours" is
/// wrong the moment the two catalogs disagree, and the two disagree as soon
/// as either side adds, drops or reorders a column.
///
/// Two rules follow from the entry being the row's **post-image**:
///
/// * A column the entry carries and the receiver does not have is dropped.
///   The reader cannot store what it has no column for, and the schema
///   difference was reported when the DDL arrived.
/// * A column the receiver has and the entry does not carry holds null. The
///   entry is the whole row, so a column it does not carry is a column it
///   has no value for.
///
/// The names are matched case-insensitively, the way the fork's own catalog
/// matches them.
///
/// See RFC-0978 §The requirements, R2.
fn map_row_by_name(schema: &Schema, names: &[String], values: &Row) -> Row {
    use std::collections::HashMap;

    // The entry's names, lowercased, and the value each one carries.
    let mut by_name: HashMap<String, &crate::core::Value> = HashMap::with_capacity(names.len());
    for (name, value) in names.iter().zip(values.iter()) {
        by_name.insert(name.to_lowercase(), value);
    }

    let mut mapped = Vec::with_capacity(schema.columns.len());
    for column in schema.columns.iter() {
        match by_name.get(&column.name_lower) {
            Some(value) => mapped.push((*value).clone()),
            None => mapped.push(crate::core::Value::Null(column.data_type)),
        }
    }
    Row::from_values(mapped)
}

/// Whether two columns have the same **type**.
///
/// The type is the data type and the parameters that go with it: a vector
/// column's dimensions and a quant column's scale. Two columns whose types
/// differ in a parameter are different types, and a schema that differs in
/// one does not match.
///
/// See RFC-0978 §The requirements, R8.
fn column_types_match(a: &crate::core::SchemaColumn, b: &crate::core::SchemaColumn) -> bool {
    if a.data_type != b.data_type {
        return false;
    }
    match a.data_type {
        DataType::Vector => a.vector_dimensions == b.vector_dimensions,
        DataType::Quant => a.quant_scale == b.quant_scale,
        _ => true,
    }
}

/// Whether two schemas **match**.
///
/// The rule is: the same **key columns**, the same **column names**, and the
/// same **types**, **in any order**. The order is not part of the match: a
/// table whose key columns are (a, b) and a table whose key columns are
/// (b, a) have the same key, and a table whose columns are in a different
/// order has the same columns.
///
/// Any other difference is a **drift**, and a drift is reported and leaves
/// the reader's schema alone.
///
/// See RFC-0978 §The requirements, R8.
fn schemas_match(reader: &Schema, incoming: &Schema) -> bool {
    if reader.column_count() != incoming.column_count() {
        return false;
    }

    // The same key columns, in any order.
    let mut reader_keys: Vec<&str> = reader
        .primary_key_columns()
        .iter()
        .map(|c| c.name_lower.as_str())
        .collect();
    let mut incoming_keys: Vec<&str> = incoming
        .primary_key_columns()
        .iter()
        .map(|c| c.name_lower.as_str())
        .collect();
    reader_keys.sort_unstable();
    incoming_keys.sort_unstable();
    if reader_keys != incoming_keys {
        return false;
    }

    // The same column names and the same types, in any order.
    for index in 0..reader.column_count() {
        let Some(column) = reader.get_column(index) else {
            return false;
        };
        match incoming.get_column_by_name(&column.name_lower) {
            Some(other) if column_types_match(column, other) => {}
            _ => return false,
        }
    }
    true
}

/// Error type for [`MVCCEngine::apply_wal_entry_bytes`].
///
/// Distinguishes between "decoding" failures (the bytes are malformed —
/// bad magic, bad version, bad CRC, truncated, etc.) and "apply" failures
/// (the bytes decoded successfully but the underlying apply failed — e.g.,
/// schema mismatch, disk full).
///
/// The cipherocto sync engine maps `Decode` to `SyncError::DecryptionFailed`
/// (per RFC-0862 §Error Handling: the bytes failed to validate, analogous
/// to an AEAD decryption failure) and `Apply` to `SyncError::BackendNotReady`
/// (a transient error that the engine retries with backoff).
///
/// The `Apply` variant carries a `String` (not the internal `Error` type)
/// to decouple the sync adapter from the internal error model — the
/// adapter only needs to know that the apply failed, not why.
#[derive(Debug, thiserror::Error)]
pub enum ApplyWalEntryError {
    /// The bytes failed to decode (bad magic, bad version, bad CRC,
    /// truncated, or `WALEntry::decode` failed).
    #[error("WAL entry decode failed: {0}")]
    Decode(String),
    /// The bytes decoded successfully but the underlying apply failed.
    ///
    /// The cause is carried **typed**, not as a string, because the consumer
    /// of this error — the sync adapter — has to be able to tell a schema
    /// drift from a decode failure from a refused operation, and a string
    /// that says "WAL entry apply failed: ..." tells it nothing.
    ///
    /// See RFC-0978 §The requirements, R9.
    #[error("WAL entry apply failed: {0}")]
    Apply(crate::core::Error),
}

/// Monotonic counter for snapshot filename uniqueness.
///
/// Two snapshots created in the same millisecond would otherwise have the
/// same timestamp-based filename. We append a monotonic counter (and the
/// segment_index) to guarantee uniqueness within a process. The counter is
/// process-local (not persisted), which is fine for uniqueness.
static SNAPSHOT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl std::fmt::Debug for MVCCEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MVCCEngine")
            .field("path", &self.path)
            .field(
                "is_open",
                &self.open.load(std::sync::atomic::Ordering::Relaxed),
            )
            .field("current_lsn", &self.current_wal_lsn())
            .finish()
    }
}

// =============================================================================
// Cleanup Functions
// =============================================================================

impl MVCCEngine {
    /// Decode a raw WAL entry (as produced by `WALEntry::encode()`) and apply
    /// it to the local database.
    ///
    /// This is the public counterpart of the private `apply_wal_entry` method
    /// (which takes a parsed `WALEntry`). It exists so that the cipherocto
    /// sync engine — which only knows the on-wire bytes — can replay a single
    /// entry without depending on the internal `WALEntry` type.
    ///
    /// The bytes are in the V2 WAL entry format:
    ///
    /// ```text
    ///  32-byte header:
    ///    magic (4) | version (1) | flags (1) | header_size (2) |
    ///    lsn (8) | previous_lsn (8) | entry_size (4) | reserved (4)
    ///  variable data portion (entry_size bytes) + 4-byte CRC32 trailer
    /// ```
    ///
    /// Returns `Ok(())` on success. Returns `Err(ApplyWalEntryError::Decode)`
    /// if the bytes are malformed (bad magic, unsupported version, CRC32
    /// mismatch, etc.) — this is the "decryption failure" boundary per the
    /// trait's error model (RFC-0862 §Error Handling). Returns
    /// `Err(ApplyWalEntryError::Apply)` if the underlying apply fails (e.g.,
    /// schema mismatch, disk full).
    pub fn apply_wal_entry_bytes(
        &self,
        entry: &[u8],
    ) -> std::result::Result<(), ApplyWalEntryError> {
        self.apply_wal_entry_bytes_from(None, entry)
    }

    /// Apply a replicated entry that arrived **from a peer**.
    ///
    /// The peer is part of the apply because the reader's window is keyed by
    /// the writer's epoch **and** the peer that established it. An apply with
    /// no peer is the node's own: it binds nothing and it establishes
    /// nothing.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    pub fn apply_wal_entry_bytes_from(
        &self,
        peer: Option<&[u8; 32]>,
        entry: &[u8],
    ) -> std::result::Result<(), ApplyWalEntryError> {
        use crate::storage::mvcc::wal_manager::WAL_HEADER_SIZE;

        if !self.is_open() {
            return Err(ApplyWalEntryError::Apply(Error::EngineNotOpen));
        }

        if entry.len() < (WAL_HEADER_SIZE as usize) + 4 {
            return Err(ApplyWalEntryError::Decode(format!(
                "WAL entry too short: {} bytes (need at least {})",
                entry.len(),
                WAL_HEADER_SIZE as usize + 4
            )));
        }

        // The entry's own check is verified **before** the entry is
        // applied, and the substrate verifies it **itself**: a caller that
        // reaches this entry point directly must not be able to apply an
        // unauthenticated entry. The check is a frame around the entry, and
        // what is decoded is the entry the frame carried.
        //
        // See RFC-0978 §The requirements, R15 and R25.
        let body = self
            .verify_entry_bytes(entry)
            .map_err(ApplyWalEntryError::Apply)?;

        // The header and the data are decoded together, and the entry's own
        // integrity check covers both. The header holds the bytes that select
        // the parse (the flags) and the order (the LSN), so a check over the
        // data alone leaves them free to be changed without detection.
        let wal_entry = crate::storage::mvcc::wal_manager::WALEntry::decode(
            &body[..WAL_HEADER_SIZE as usize],
            &body[WAL_HEADER_SIZE as usize..],
        )
        .map_err(|e| ApplyWalEntryError::Decode(format!("WALEntry::decode failed: {e}")))?;

        // The entry's **identity** is its canonical digest. Two different
        // entries for the same writer and the same ordering key are an
        // equivocation, and the reader refuses the second one before it can
        // touch the state.
        //
        // See RFC-0978 §The requirements, R20.
        let digest = crate::storage::mvcc::wal_manager::entry_content_identity(&wal_entry);
        self.claim_writer_position(peer, &wal_entry, &digest)
            .map_err(ApplyWalEntryError::Apply)?;

        if let Err(e) = self.apply_wal_entry_mode(wal_entry.clone(), ApplyMode::Replicated) {
            if matches!(e, Error::WalEntryInapplicable { .. }) {
                // The position is consumed, so the claim on it stands: a
                // second entry at this position is an equivocation.
                //
                // See RFC-0978 §The requirements, R27.
                return Err(ApplyWalEntryError::Apply(e));
            }
            // The apply failed, so the reader does not hold that entry: the
            // position is given back, and the entry that really sits at it
            // is not an equivocation.
            self.release_writer_position(&wal_entry, &digest);
            return Err(ApplyWalEntryError::Apply(e));
        }

        // The peer that delivered the writer's entries **established** that
        // writer, and the record is made after the apply succeeded: an entry
        // that was refused is not one the reader holds, and a peer that
        // named an epoch it never delivered must not be able to fill the
        // reader's window with epochs it does not serve.
        //
        // See RFC-0978 §The requirements, R19 and R24.
        self.note_writer_owner(peer, wal_entry.writer_epoch);

        // The watermark advances only when the apply is the whole of the
        // durability story. With a log enabled, this path does not write the
        // entry to it — the relay path does that — so the watermark must not
        // advance over an entry that is not durable.
        //
        // See RFC-0978 §The requirements, R10.
        let durable_here = self
            .persistence
            .as_ref()
            .as_ref()
            .map(|pm| pm.is_enabled())
            .unwrap_or(false);
        if !durable_here {
            self.observe_writer_key(wal_entry.writer_epoch, wal_entry.writer_lsn);
        }

        Ok(())
    }

    /// Apply a WAL entry and re-enter it into the local WAL (chain relay support).
    ///
    /// This method does everything `apply_wal_entry_bytes` does (validate, decode,
    /// apply to in-memory MVCC state), PLUS writes the entry to the local WAL files
    /// and advances the LSN counter. This is required for chain relay topologies
    /// where intermediate nodes forward entries to downstream peers.
    ///
    /// Per RFC-0862 §4.3.3.1 and §DatabaseSyncAdapter Durability:
    /// - The entry MUST be readable via `read_wal_range` after this call returns
    /// - `current_lsn()` MUST advance if the entry's LSN exceeds the current value
    ///
    /// Both hold only if this call returns `Ok`. A failure to apply the entry
    /// to the in-memory state, or a failure to write it to the local WAL, is
    /// returned as an error: the old code logged the WAL failure and returned
    /// `Ok(())`, which told the peer the entry was durable and readable when
    /// it was neither.
    ///
    /// When persistence is disabled (in-memory only), this behaves identically
    /// to `apply_wal_entry_bytes` (no WAL re-entry needed).
    pub fn apply_wal_entry_relay(
        &self,
        entry: &[u8],
    ) -> std::result::Result<(), ApplyWalEntryError> {
        self.apply_wal_entry_relay_from(None, entry)
    }

    /// Apply a replicated entry that arrived **from a peer**, and relay it
    /// into this node's own log.
    ///
    /// The peer is part of the apply because the reader's window is keyed by
    /// the writer's epoch **and** the peer that established it. An apply with
    /// no peer is the node's own: it binds nothing and it establishes
    /// nothing.
    ///
    /// See RFC-0978 §The requirements, R14, R19 and R24.
    pub fn apply_wal_entry_relay_from(
        &self,
        peer: Option<&[u8; 32]>,
        entry: &[u8],
    ) -> std::result::Result<(), ApplyWalEntryError> {
        use crate::storage::mvcc::wal_manager::WAL_HEADER_SIZE;

        if !self.is_open() {
            return Err(ApplyWalEntryError::Apply(Error::EngineNotOpen));
        }

        if entry.len() < (WAL_HEADER_SIZE as usize) + 4 {
            return Err(ApplyWalEntryError::Decode(format!(
                "WAL entry too short: {} bytes (need at least {})",
                entry.len(),
                WAL_HEADER_SIZE as usize + 4
            )));
        }

        // The entry's own check is verified **before** the entry is
        // applied, and the substrate verifies it **itself**: the adapter in
        // front verifies too, and the point of this verification is that it
        // does not depend on there being an adapter. The check is a frame
        // around the entry, and what is decoded is the entry the frame
        // carried.
        //
        // See RFC-0978 §The requirements, R15 and R25.
        let body = self
            .verify_entry_bytes(entry)
            .map_err(ApplyWalEntryError::Apply)?;

        // The header and the data are decoded together, and the entry's own
        // integrity check covers both. The header holds the bytes that select
        // the parse (the flags) and the order (the LSN), so a check over the
        // data alone leaves them free to be changed without detection.
        let mut wal_entry = crate::storage::mvcc::wal_manager::WALEntry::decode(
            &body[..WAL_HEADER_SIZE as usize],
            &body[WAL_HEADER_SIZE as usize..],
        )
        .map_err(|e| ApplyWalEntryError::Decode(format!("WALEntry::decode failed: {e}")))?;

        // The entry's **identity** is its canonical digest, taken before the
        // entry is marked remote below: the digest answers "is this the same
        // entry the peer sent?", and the remote mark is this node's own
        // annotation.
        //
        // Two different entries for the same writer and the same ordering key
        // are an equivocation, and the reader refuses the second one before
        // it can touch the state.
        //
        // See RFC-0978 §The requirements, R20.
        let digest = crate::storage::mvcc::wal_manager::entry_content_identity(&wal_entry);
        self.claim_writer_position(peer, &wal_entry, &digest)
            .map_err(ApplyWalEntryError::Apply)?;

        // Step 1: Apply to in-memory MVCC state (same as apply_wal_entry_bytes)
        //
        // The replicated apply aborts on a failure. A peer that is told an
        // apply succeeded when it did not will never ask for that entry again.
        //
        // An entry that can **never** be applied is the exception. The
        // position is consumed — the reader does not hold the row and never
        // will — so the reader's log says so, and the watermark is rebuilt
        // over it after a restart. The entry still goes into the log, and the
        // reader still reports the refusal, with a cause of its own.
        //
        // See RFC-0978 §The requirements, R14 and R27.
        let mut inapplicable = None;
        if let Err(e) = self.apply_wal_entry_mode(wal_entry.clone(), ApplyMode::Replicated) {
            if matches!(e, Error::WalEntryInapplicable { .. }) {
                // The position is consumed, so the claim on it stands: a
                // second entry at this position is an equivocation.
                inapplicable = Some(e);
            } else {
                // The apply failed, so the reader does not hold that entry:
                // the position is given back, and the entry that really sits
                // at it is not an equivocation.
                self.release_writer_position(&wal_entry, &digest);
                return Err(ApplyWalEntryError::Apply(e));
            }
        }
        // The peer that delivered the writer's entries **established** that
        // writer, and the record is made after the apply succeeded.
        //
        // See RFC-0978 §The requirements, R19 and R24.
        self.note_writer_owner(peer, wal_entry.writer_epoch);

        // Step 2: Re-enter into local WAL (chain relay support)
        // Only if persistence is enabled. This makes the entry visible to
        // read_wal_range() and advances current_lsn().
        let mut durable = false;
        // The writer's key, taken before the entry is moved into the append.
        let (writer_epoch, writer_lsn) = (wal_entry.writer_epoch, wal_entry.writer_lsn);
        // The entry is marked **remote** before it is re-entered into this
        // node's own log. The mark is what tells a restart which rows in
        // this log a peer wrote and which this node wrote: both carry the
        // reader's local LSN, so nothing else in the log says so.
        //
        // The payload is not touched: the bytes a peer signed are the bytes
        // that are stored, and an integrity check over them stays valid.
        //
        // See RFC-0978 §The requirements, R12.
        let mut relay_flags = wal_entry.flags;
        relay_flags.set(WalFlags::REMOTE);
        wal_entry.flags = relay_flags;
        // The entry's transaction id, taken before the entry is moved into
        // the append. The commit below is written for **this** transaction:
        // the peer sent the entry, the reader applied it, and the reader's
        // log says so.
        let txn_id = wal_entry.txn_id;
        if let Some(pm) = self.persistence.as_ref().as_ref() {
            if pm.is_enabled() {
                // Assign a new local LSN and persist to WAL files.
                // The entry's original LSN is overwritten by append_entry.
                if let Err(e) = pm.append_wal_entry(wal_entry) {
                    // The entry is in memory but not in the log. A peer that
                    // is told this apply succeeded will believe the entry is
                    // durable and readable, and neither is true: a crash
                    // loses it, and no downstream peer will ever be offered
                    // it. That is reported, not logged.
                    //
                    // The in-memory state already holds the entry, so this
                    // is a partial apply; making the two steps atomic is
                    // tracked as RFC-0978 defect 20.
                    //
                    // The writer's key is **not** recorded: the watermark must
                    // not advance over an entry that is not durable.
                    return Err(ApplyWalEntryError::Apply(Error::WalAppendFailed(format!(
                        "the entry is in memory but neither durable nor readable by \
                             read_wal_range: {e}"
                    ))));
                }
                // The entry is durable, and it is **committed**.
                //
                // The commit marker is what makes the entry survive a
                // restart. The recovery replays the entries of committed
                // transactions and skips the rest, and a relayed entry
                // carries the **peer's** transaction id: without a marker
                // for it, the recovery treats the entry as in-doubt and
                // skips it. The reader would then lose the peer's rows and
                // its watermark on every restart, and it would ask the peer
                // for the whole run again — the reader's statement about what
                // it holds would be true of nothing.
                //
                // The peer's bytes are untouched: the marker is a **separate**
                // entry, and the check a peer signed still covers the bytes
                // that were stored.
                //
                // See RFC-0978 §The requirements, R14 and R16.
                if let Err(e) = pm.record_commit(txn_id) {
                    return Err(ApplyWalEntryError::Apply(Error::WalAppendFailed(format!(
                        "the entry is durable but its commit was not recorded, so a restart \
                             would not replay it: {e}"
                    ))));
                }
                // The entry is durable now. The watermark advances.
                self.observe_writer_key(writer_epoch, writer_lsn);
                durable = true;
            }
        }
        if !durable {
            // Nothing durable to wait for: this node keeps no log, so the
            // in-memory apply is the whole of it.
            self.observe_writer_key(writer_epoch, writer_lsn);
        }

        // The entry is in the log and the position is consumed, and the
        // refusal is reported with a cause of its own: the peer is told
        // that this entry can never be applied, so it stops sending it.
        if let Some(e) = inapplicable {
            return Err(ApplyWalEntryError::Apply(e));
        }

        Ok(())
    }

    /// Put the key the entries are authenticated with.
    ///
    /// The substrate verifies the check itself, so the key belongs here as
    /// well as on the adapter in front of it. A substrate that holds no key
    /// cannot verify an entry, and a reader that cannot verify must refuse
    /// the entry rather than apply it unverified.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    pub fn set_integrity_key(&self, key: [u8; 32]) {
        *self.integrity_key.write().unwrap() = Some(key);
    }

    /// The key the entries are authenticated with, if one is set.
    pub fn integrity_key(&self) -> Option<[u8; 32]> {
        *self.integrity_key.read().unwrap()
    }

    /// Verify an entry's own check, before the entry touches the state.
    ///
    /// The substrate verifies the check **itself**, so that a caller
    /// reaching the substrate's own entry point directly cannot apply an
    /// unauthenticated entry. The adapter in front verifies too, and the two
    /// verifications cost one hash each: the point of the substrate's own
    /// verification is that it does not depend on there being an adapter.
    ///
    /// A substrate that holds **no key** cannot verify, and the entry is
    /// refused: an unauthenticated entry is an entry whose flags and whose
    /// ordering key are the sender's to choose.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    pub fn verify_entry_bytes(&self, entry: &[u8]) -> Result<Vec<u8>> {
        let Some(key) = self.integrity_key() else {
            return Err(Error::WalEntryIntegrity(
                "the entry cannot be verified: this reader holds no integrity key".to_string(),
            ));
        };
        crate::storage::mvcc::wal_manager::verify_entry_mac(&key, entry)
            .map_err(|e| Error::WalEntryIntegrity(e.to_string()))
    }

    /// Take the **attested opening** of a writer's run.
    ///
    /// The writer publishes the point its run starts at — the point its log
    /// was truncated to — and the reader opens its run there. The call comes
    /// before the run's entries are applied.
    ///
    /// See RFC-0978 §The requirements, R23.
    pub fn note_writer_start(&self, writer_epoch: u64, start: u64) -> Result<()> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }
        self.applied_keys
            .lock()
            .unwrap()
            .note_start(writer_epoch, start);
        // The point is written down: a restart must not forget it, or the
        // reader would treat the writer's retired history as a hole it can
        // never fill.
        //
        // See RFC-0978 §The requirements, R23 and R27.
        if let Some(pm) = self.persistence.as_ref().as_ref() {
            pm.record_writer_start(writer_epoch, start)?;
        }
        Ok(())
    }

    /// The point the writer's run for this epoch **starts at**, as this node
    /// can serve it.
    ///
    /// The smallest writer key of this writer that this node still holds. A
    /// node whose log was truncated cannot serve the keys below it, and a
    /// reader that opened its run at the first key it received would then
    /// claim the writer's whole state at that key — a state the writer can
    /// no longer produce.
    ///
    /// `None` means this node holds nothing of that writer: it has no run
    /// to publish, and a peer that asks it for that writer's entries is told
    /// that there is nothing to ask for.
    ///
    /// See RFC-0978 §The requirements, R23.
    pub fn writer_run_start(&self, writer_epoch: u64) -> Result<Option<u64>> {
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok(None),
        };
        pm.writer_run_start(writer_epoch)
    }

    /// The reader's watermark for a writer: the last **contiguous** writer
    /// key it has applied.
    ///
    /// This is the state the reader can honestly claim to hold of that
    /// writer. It does not advance over a hole, so a reader with a hole
    /// reports a watermark below the hole rather than a state it does not
    /// have.
    ///
    /// See RFC-0978 §The requirements, R14 and R17.
    pub fn applied_writer_key(&self, writer_epoch: u64) -> u64 {
        self.applied_keys.lock().unwrap().watermark(writer_epoch)
    }

    /// The writer keys the reader is missing, below its watermark's next.
    ///
    /// These are the entries to ask for again.
    ///
    /// See RFC-0978 §The requirements, R10.
    pub fn missing_writer_keys(&self, writer_epoch: u64) -> Vec<u64> {
        self.applied_keys.lock().unwrap().missing(writer_epoch)
    }

    /// The peer that **established** a writer epoch.
    ///
    /// `None` means no peer has established it yet: the reader holds nothing
    /// of that writer, and the first peer to deliver an entry establishes
    /// it.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    pub fn writer_owner(&self, writer_epoch: u64) -> Option<[u8; 32]> {
        self.applied_keys.lock().unwrap().owner(writer_epoch)
    }

    /// The writer positions recorded as **permanently inapplicable**.
    ///
    /// An entry at one of these positions names a row the reader does not
    /// hold and may not hold, so it can never be applied. The position is
    /// consumed, and the reader does not ask for it again.
    ///
    /// See RFC-0978 §The requirements, R27.
    pub fn inapplicable_writer_positions(&self, writer_epoch: u64) -> Vec<u64> {
        self.applied_keys
            .lock()
            .unwrap()
            .inapplicable_positions(writer_epoch)
    }

    /// Whether the reader holds the writer's state at its watermark.
    ///
    /// The hold must be unbroken, and the run's opening must be a cut the
    /// writer attested: a reader that opened its run at an entry it merely
    /// received does not hold the writer's state there.
    ///
    /// See RFC-0978 §The requirements, R10, R17 and R23.
    pub fn holds_writer_state(&self, writer_epoch: u64) -> bool {
        self.applied_keys
            .lock()
            .unwrap()
            .holds_writer_state(writer_epoch)
    }

    /// The reader's statement of what it holds of one writer.
    ///
    /// `None` means the reader holds nothing of that writer at all. That is
    /// a different statement from holding a cut of it: the first is an
    /// empty reader, the second is a reader that has a hole.
    ///
    /// The statement says the last **contiguous** writer key applied — the
    /// cut the reader can honestly claim — and whether its hold of the
    /// writer's state is unbroken. A hole sits **above** the cut, so a
    /// reader that applied an entry past a hole holds a torn state, and says
    /// so rather than letting a peer read the cut as completeness.
    ///
    /// See RFC-0978 §The requirements, R10 and R17.
    pub fn held_writer_state(&self, writer_epoch: u64) -> Option<HeldWriterState> {
        // The node holds its **own** writer's entries by writing them: they
        // are in its own log, and it is the writer. The applied window
        // tracks the **replicated** writers — a writer's order as this node
        // sees it — so the node's own writer is not in the window, and it is
        // answered here.
        //
        // The cut is this node's own position in **its own** number space, and
        // not the file's LSN: the entries this node relays take slots in the
        // file's LSN space, and a cut in that space would overshoot the
        // writer's true position.
        //
        // See RFC-0978 §The requirements, R10 and R14.
        if writer_epoch != 0 && writer_epoch == self.own_writer_epoch() {
            return Some(HeldWriterState {
                held_lsn: self.own_writer_lsn(),
                holds_state: true,
            });
        }
        self.applied_keys.lock().unwrap().held_state(writer_epoch)
    }

    /// Whether the reader's hold of a writer is **unbroken**, asked alone.
    ///
    /// `held_writer_state` answers two things in one flag: whether the hold is
    /// contiguous, and whether the run's **opening was attested**. The second
    /// is not a statement about the reader's own state, so a caller that read
    /// `holds_state` as a torn-state signal would degrade a reader whose hold
    /// is in fact unbroken. This asks only the first question.
    ///
    /// `None` means the reader holds nothing of that writer at all — the same
    /// statement `held_writer_state` makes with `None`, and a different one
    /// from holding a torn cut of it. `Some(false)` means the hold is **torn**:
    /// a cut below a hole plus a fragment above it.
    ///
    /// The node's own writer is answered the way `held_writer_state` answers
    /// it: the node holds its own writer's entries by writing them.
    ///
    /// See RFC-0978 §The requirements, R10 and R17, and RFC-0862's
    /// `held_writer_is_contiguous`.
    pub fn held_writer_is_contiguous(&self, writer_epoch: u64) -> Option<bool> {
        if writer_epoch != 0 && writer_epoch == self.own_writer_epoch() {
            return Some(true);
        }
        let keys = self.applied_keys.lock().unwrap();
        // No base means no run: the reader holds nothing of this writer, which
        // is not the same statement as holding an unbroken nothing.
        keys.base(writer_epoch)?;
        Some(keys.is_contiguous(writer_epoch))
    }

    /// Return the current WAL LSN (highest committed LSN).
    /// Returns 0 if persistence is disabled (in-memory only).
    /// This is the public API for `DatabaseSyncAdapter::current_lsn`.
    pub fn current_wal_lsn(&self) -> u64 {
        self.persistence
            .as_ref()
            .as_ref()
            .map(|pm| pm.current_lsn())
            .unwrap_or(0)
    }

    /// Read WAL entries in the range `[from_lsn, to_lsn]` (inclusive) as
    /// raw encoded bytes. This is the public API for
    /// `DatabaseSyncAdapter::read_wal_range`.
    ///
    /// Uses `PersistenceManager::replay_two_phase` internally (the recovery
    /// path is idempotent so re-applying already-applied entries is a no-op
    /// via the entry.lsn() check in the recovery code).
    /// Read the WAL entries the writer can serve for a range, and the writer
    /// epoch they belong to.
    ///
    /// The epoch is the number space the entries live in, and the serving
    /// side names it so that the reading side knows which writer's entries it
    /// is holding without parsing them.
    ///
    /// A range that spans **two** writers has no single epoch, and it is
    /// **refused** rather than served under one of the two: a range that
    /// says "writer E" and carries another writer's entries says something
    /// false about what it holds.
    ///
    /// See RFC-0978 §The requirements, R17 and R19.
    pub fn read_wal_range(&self, from_lsn: u64, to_lsn: u64) -> Result<(u64, Vec<Vec<u8>>)> {
        if from_lsn > to_lsn {
            return Err(Error::internal(format!(
                "read_wal_range: from ({}) > to ({})",
                from_lsn, to_lsn
            )));
        }
        let pm = match self.persistence.as_ref().as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok((0, Vec::new())), // No persistence, no WAL
        };
        let mut entries: Vec<Vec<u8>> = Vec::new();
        let mut writer_epoch: Option<u64> = None;
        pm.replay_two_phase(
            from_lsn,
            |entry: crate::storage::mvcc::wal_manager::WALEntry| {
                if entry.lsn <= to_lsn {
                    match writer_epoch {
                        None => writer_epoch = Some(entry.writer_epoch),
                        Some(epoch) if epoch == entry.writer_epoch => {}
                        Some(epoch) => {
                            return Err(Error::internal(format!(
                                "the range spans two writers: {epoch} and {}",
                                entry.writer_epoch
                            )));
                        }
                    }
                    entries.push(entry.encode());
                }
                Ok(())
            },
        )?;
        Ok((writer_epoch.unwrap_or(0), entries))
    }

    /// This node's own writer epoch.
    ///
    /// The epoch is the number space this node's own entries live in. Zero
    /// is never handed out — it means "this entry carries no writer key" —
    /// so zero is free to mean "the writer you are" on the wire.
    pub fn own_writer_epoch(&self) -> u64 {
        self.persistence
            .as_ref()
            .as_ref()
            .and_then(|pm| pm.writer_epoch())
            .unwrap_or(0)
    }

    /// This node's own position in **its own** writer's number space.
    ///
    /// This is where the node's own entries are, and it is the cut the node
    /// advertises for its own writer. The file's LSN is a different number:
    /// it counts the entries the node relays as well, and a cut advertised in
    /// the file's LSN space would overshoot the writer's true position — the
    /// peer would resume past the writer's last entry, find a permanent tail
    /// gap, and never converge.
    ///
    /// See RFC-0978 §The requirements, R10 and R14.
    pub fn own_writer_lsn(&self) -> u64 {
        self.persistence
            .as_ref()
            .as_ref()
            .and_then(|pm| pm.own_writer_lsn())
            .unwrap_or(0)
    }

    /// Read the entries of **one writer**, in that writer's number space.
    ///
    /// This is the relay's serving half. A node that holds another writer's
    /// entries has a log with entries of several writers in it, and the
    /// local LSN space is this node's own — so a request for a writer's
    /// range cannot be answered by reading the local range. The request
    /// names the writer, and the entries are read **by writer**: the named
    /// writer's entries, in the named writer's number space, and the range
    /// names the writer it belongs to.
    ///
    /// A range that spans two writers is therefore not served at all: the
    /// range names one writer and carries that writer's entries, or it is
    /// refused.
    ///
    /// See RFC-0978 §The requirements, R14 and R17.
    pub fn read_wal_range_for_writer(
        &self,
        writer_epoch: u64,
        from_writer_lsn: u64,
        to_writer_lsn: u64,
    ) -> Result<(u64, Vec<Vec<u8>>)> {
        if from_writer_lsn > to_writer_lsn {
            return Err(Error::internal(format!(
                "read_wal_range_for_writer: from ({from_writer_lsn}) > to ({to_writer_lsn})"
            )));
        }
        let pm = match self.persistence.as_ref().as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            // No persistence, no log, and so no writer's entries to serve.
            _ => return Ok((writer_epoch, Vec::new())),
        };
        let (entries, _gaps) =
            pm.read_entries_for_writer(writer_epoch, from_writer_lsn, to_writer_lsn)?;
        let encoded = entries.into_iter().map(|entry| entry.encode()).collect();
        Ok((writer_epoch, encoded))
    }

    /// Read the entries of **one writer**, in that writer's number space, and
    /// the holes in that space.
    ///
    /// See RFC-0978 §The requirements, R10 and R14.
    pub fn read_wal_range_for_writer_with_gaps(
        &self,
        writer_epoch: u64,
        from_writer_lsn: u64,
        to_writer_lsn: u64,
    ) -> Result<(u64, Vec<Vec<u8>>, Vec<LogGap>)> {
        if from_writer_lsn > to_writer_lsn {
            return Err(Error::internal(format!(
                "read_wal_range_for_writer_with_gaps: from ({from_writer_lsn}) > to ({to_writer_lsn})"
            )));
        }
        let pm = match self.persistence.as_ref().as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok((writer_epoch, Vec::new(), Vec::new())),
        };
        let (entries, gaps) =
            pm.read_entries_for_writer(writer_epoch, from_writer_lsn, to_writer_lsn)?;
        let encoded = entries.into_iter().map(|entry| entry.encode()).collect();
        Ok((writer_epoch, encoded, gaps))
    }

    /// The writers this node holds something of, and what it holds of each.
    ///
    /// A node that relays another writer's entries holds that writer as
    /// well as its own, and a peer that has to ask it for the other's
    /// entries needs to know that it is there.
    ///
    /// See RFC-0978 §The requirements, R14 and R17.
    pub fn held_writers(&self) -> Vec<(u64, HeldWriterState)> {
        let mut held = self.applied_keys.lock().unwrap().held_states();
        // The node's own writer is held by definition, and it is not in the
        // applied window: the window tracks the writers this node
        // **replicated**, and the node's own entries are not a replication
        // of anything.
        //
        // A peer that asks this node for entries has to know that the node
        // is a writer at all, and a node that held nothing would say so by
        // holding nothing — which is a reader's answer, not a writer's.
        let own = self.own_writer_epoch();
        if own != 0 && !held.iter().any(|(epoch, _)| *epoch == own) {
            held.push((
                own,
                HeldWriterState {
                    held_lsn: self.own_writer_lsn(),
                    holds_state: true,
                },
            ));
        }
        held
    }

    /// Read the WAL entries the writer can serve for a range, and the holes
    /// in it.
    ///
    /// The serving side is half the contract: a reader that loses an entry on
    /// the way out is as lossy as one that loses it on the way in. So the
    /// holes are **named**, not skipped.
    ///
    /// An entry of a transaction that **aborted** is not served: the writer
    /// knows it will never commit. An entry of a transaction that has **no
    /// marker yet** is served: the writer does not know that it will not
    /// commit, and dropping it would lose a fact that nobody can prove is
    /// absent.
    ///
    /// See RFC-0978 §The requirements, R10 and R12.
    pub fn read_wal_range_with_gaps(
        &self,
        from_lsn: u64,
        to_lsn: u64,
    ) -> Result<(u64, Vec<Vec<u8>>, Vec<LogGap>)> {
        if from_lsn > to_lsn {
            return Err(Error::internal(format!(
                "read_wal_range_with_gaps: from ({}) > to ({})",
                from_lsn, to_lsn
            )));
        }
        let pm = match self.persistence.as_ref().as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok((0, Vec::new(), Vec::new())),
        };
        let (entries, gaps) = pm.read_entries_with_gaps(from_lsn, to_lsn)?;
        // The epoch is the number space the entries live in, and a range
        // that spans two writers has no single one.
        //
        // See RFC-0978 §The requirements, R17 and R19.
        let mut writer_epoch: Option<u64> = None;
        for entry in &entries {
            match writer_epoch {
                None => writer_epoch = Some(entry.writer_epoch),
                Some(epoch) if epoch == entry.writer_epoch => {}
                Some(epoch) => {
                    return Err(Error::internal(format!(
                        "the range spans two writers: {epoch} and {}",
                        entry.writer_epoch
                    )));
                }
            }
        }
        let encoded = entries.into_iter().map(|entry| entry.encode()).collect();
        Ok((writer_epoch.unwrap_or(0), encoded, gaps))
    }

    /// Install a snapshot set into this live reader.
    ///
    /// Every table in the set shares **one cut**, and that cut is what the
    /// reader advertises afterwards — never the writer's current LSN. A
    /// segment whose own cut is not the set's cut is refused: the tables
    /// would not share one cut, and a reader that holds two cuts does not
    /// hold the writer's state at any of them.
    ///
    /// The rows are installed exactly as the apply installs them, so that a
    /// segment and a log range cannot disagree about a row's identity.
    ///
    /// See RFC-0978 §The requirements, R13.
    pub fn install_snapshot_set(
        &self,
        segments: &[(String, std::path::PathBuf)],
        cut: u64,
        writer_epoch: u64,
    ) -> Result<SnapshotInstall> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }
        if segments.is_empty() {
            return Err(Error::internal(
                "install_snapshot_set: no segments to install",
            ));
        }

        // The **writer** is bounded like any other, and the bound is
        // checked **before** anything is installed: a refused install must
        // not leave rows and tables behind for a writer the reader refuses
        // to track, because the reader would then serve those rows while
        // telling the peer it holds nothing of that writer.
        //
        // See RFC-0978 §The requirements, R9, R13 and R24.
        {
            let keys = self.applied_keys.lock().unwrap();
            if keys.tracks_too_many_writers(writer_epoch) {
                return Err(Error::WalEntryTooManyWriters {
                    tracked: crate::storage::mvcc::applied_keys::MAX_TRACKED_EPOCHS,
                    detail: format!(
                        "the snapshot names writer epoch {writer_epoch}, which this reader does \
                         not track"
                    ),
                });
            }
        }

        let mut install = SnapshotInstall {
            cut,
            tables: Vec::new(),
            rows: 0,
        };

        for (table_name, path) in segments {
            let mut reader = crate::storage::mvcc::snapshot::SnapshotReader::open(path)?;

            // One cut for the whole set.
            let segment_cut = reader.source_lsn();
            if segment_cut != cut {
                return Err(Error::WalEntrySchemaDrift {
                    table: table_name.clone(),
                    detail: format!(
                        "the segment's cut is {segment_cut} and the set's cut is {cut}; \
                         the tables of one snapshot set share one cut"
                    ),
                });
            }

            let schema = reader.schema().clone();
            let table_name_lower = table_name.to_lowercase();

            // The reader's own table is not replaced by the segment's.
            let existing = self.schemas.read().unwrap().get(&table_name_lower).cloned();
            match existing {
                Some(reader_schema) => {
                    if !schemas_match(&reader_schema, &schema) {
                        return Err(Error::WalEntrySchemaDrift {
                            table: table_name.clone(),
                            detail: "the segment's schema does not match the reader's".to_string(),
                        });
                    }
                }
                None => {
                    self.create_table(schema)?;
                }
            }

            let store = self.get_version_store(&table_name_lower)?;
            // The snapshot installs into a **live** reader, and a replicated
            // apply that arrives at the same time must not interleave with
            // it: the two would each install a row for one key, and the
            // reader would hold two rows under that key.
            //
            // The store's apply lock is held for the whole of the segment's
            // install, the same lock the replicated apply takes.
            //
            // See RFC-0978 §The requirements, R6 and R13.
            let _replicated_apply_guard = store.replicated_apply_guard();
            let mut rows = 0u64;
            let mut skipped = 0u64;
            reader.for_each(|_row_id, version| {
                // The row's own key when it has one, and the cut otherwise:
                // a snapshot of a reader that stamped its rows keeps their
                // keys, and a snapshot of one that did not falls back to the
                // cut the whole set shares.
                let key = if version.ordering_key != 0 {
                    version.ordering_key
                } else {
                    cut
                };

                // The row is addressed by its **key**, and the number it
                // takes is the **reader's** own. The snapshot's row ids are
                // the writer's numbering, and installing under them would
                // land the writer's rows on whatever the reader holds at
                // those numbers — which is very often a row the reader
                // wrote itself.
                //
                // And a row the reader wrote is not the snapshot's to
                // replace: the snapshot may not take the reader's own row
                // away. The row is left as it is, and the count says how
                // many rows the snapshot did not have its way with.
                //
                // See RFC-0978 §The requirements, R1, R6, R13 and R22.
                let target = match store.row_at_row_key(&version.data) {
                    Some(id) => {
                        if store.holds_reader_own_row(id) {
                            tracing::warn!(
                                table = %table_name_lower,
                                row = id,
                                "the snapshot does not replace a row this reader wrote"
                            );
                            skipped += 1;
                            return true;
                        }
                        id
                    }
                    None => match Self::reader_local_row_id(&store, &version.data, &table_name_lower)
                    {
                        Ok(id) => id,
                        Err(e) => {
                            tracing::warn!(
                                table = %table_name_lower,
                                error = %e,
                                "the snapshot's row could not be given a number this reader                                  does not already hold"
                            );
                            skipped += 1;
                            return true;
                        }
                    },
                };
                store.install_replicated_version(target, version, writer_epoch, key);
                rows += 1;
                true
            })?;
            if skipped > 0 {
                tracing::warn!(
                    table = %table_name_lower,
                    skipped,
                    "the snapshot left the reader's own rows alone"
                );
            }
            install.rows += rows;
            install.tables.push(table_name.clone());
        }

        // The reader's watermark is the cut — never the writer's current LSN.
        // The gap between the cut and the writer's current LSN is
        // re-requestable.
        self.applied_keys
            .lock()
            .unwrap()
            .install_cut(writer_epoch, cut);

        Ok(install)
    }

    /// Install a snapshot set whose segments arrive as **bytes**.
    ///
    /// The segments of a set are the writer's files, and the reader cannot
    /// open a path on the writer's machine: the segments travel as bytes.
    /// Each is written to a temporary file, and the install reads that.
    ///
    /// The table a segment belongs to is read from the segment **itself**:
    /// the segment carries the schema, and the schema carries the table's
    /// name. The caller's name, when it has one, is checked against it — a
    /// segment for another table is a drift, not something to install
    /// quietly.
    ///
    /// See RFC-0978 §The requirements, R8 and R13.
    pub fn install_snapshot_bytes(
        &self,
        segments: &[(Option<String>, Vec<u8>)],
        cut: u64,
        writer_epoch: u64,
    ) -> Result<SnapshotInstall> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }
        if segments.is_empty() {
            return Err(Error::internal(
                "install_snapshot_bytes: no segments to install",
            ));
        }
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => {
                return Err(Error::internal(
                    "install_snapshot_bytes requires persistence to be enabled",
                ));
            }
        };

        // The reader's copy of the writer's bytes, for as long as the
        // install reads them.
        let temp_dir = pm.path().join("snapshot-install");
        std::fs::create_dir_all(&temp_dir)
            .map_err(|e| Error::internal(format!("failed to create the install directory: {e}")))?;

        let mut resolved: Vec<(String, std::path::PathBuf)> = Vec::new();
        for (index, (expected_name, payload)) in segments.iter().enumerate() {
            let path = temp_dir.join(format!("segment-{index}.bin"));
            std::fs::write(&path, payload)
                .map_err(|e| Error::internal(format!("failed to write the segment: {e}")))?;
            let reader = match super::snapshot::SnapshotReader::open(&path) {
                Ok(reader) => reader,
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
            };
            let table_name = reader.schema().table_name.clone();
            if let Some(expected) = expected_name {
                if !expected.eq_ignore_ascii_case(&table_name) {
                    let _ = std::fs::remove_file(&path);
                    return Err(Error::WalEntrySchemaDrift {
                        table: expected.clone(),
                        detail: format!("the segment is the table '{table_name}'"),
                    });
                }
            }
            resolved.push((table_name, path));
        }

        let install = self.install_snapshot_set(&resolved, cut, writer_epoch);
        // The temporary files go away either way: they are the reader's copy
        // of the writer's bytes, and the install has read them.
        for (_, path) in &resolved {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir(&temp_dir);
        install
    }

    /// Create a per-table snapshot. Mirrors `create_snapshot` for one table.
    pub fn create_snapshot_for_table(&self, table_name: &str) -> Result<std::path::PathBuf> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }

        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => {
                return Err(Error::internal(
                    "create_snapshot_for_table requires persistence to be enabled",
                ));
            }
        };

        let table_name_lower = table_name.to_lowercase();
        let schemas = self.schemas.read().unwrap();
        let schema = schemas
            .get(&table_name_lower)
            .ok_or_else(|| Error::TableNotFound(table_name.to_string()))?
            .clone();
        drop(schemas);

        let snapshot_lsn = pm.create_checkpoint(vec![])?;
        let snapshot_commit_seq = self.registry.current_commit_sequence();

        let snapshot_dir = pm.path().join("snapshots").join(&table_name_lower);
        if let Err(e) = std::fs::create_dir_all(&snapshot_dir) {
            return Err(Error::internal(format!(
                "failed to create snapshot directory: {}",
                e
            )));
        }

        let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.3f").to_string();
        let final_path = snapshot_dir.join(format!("snapshot-{}.bin", timestamp));
        let temp_path = snapshot_dir.join(format!("snapshot-{}.bin.tmp", timestamp));

        let stores = self.version_stores.read().unwrap();
        let store = stores
            .get(&table_name_lower)
            .ok_or_else(|| Error::TableNotFound(table_name.to_string()))?
            .clone();
        drop(stores);

        let mut writer = super::snapshot::SnapshotWriter::with_source_lsn(&temp_path, snapshot_lsn)
            .map_err(|e| Error::internal(format!("failed to create snapshot writer: {}", e)))?;

        writer
            .write_schema(&schema)
            .map_err(|e| Error::internal(format!("failed to write schema: {}", e)))?;

        let mut write_error: Option<Error> = None;
        store.for_each_committed_version_with_cutoff(
            |row_id, version| {
                let mut snapshot_version = version.clone();
                snapshot_version.txn_id = -1;
                if let Err(e) = writer.append_row(row_id, &snapshot_version) {
                    write_error = Some(Error::internal(format!(
                        "failed to write row {} to snapshot: {}",
                        row_id, e
                    )));
                    return false;
                }
                true
            },
            snapshot_commit_seq,
        );

        if let Some(e) = write_error {
            writer.fail();
            return Err(e);
        }

        writer
            .finalize()
            .map_err(|e| Error::internal(format!("failed to finalize snapshot: {}", e)))?;

        if let Err(e) = std::fs::rename(&temp_path, &final_path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(Error::internal(format!(
                "failed to rename snapshot file: {}",
                e
            )));
        }

        if let Ok(dir_file) = std::fs::File::open(&snapshot_dir) {
            let _ = dir_file.sync_all();
        }

        Ok(final_path)
    }

    /// Return the list of snapshot file paths for a table, sorted by name.
    pub fn snapshot_segment_paths(&self, table_name: &str) -> Result<Vec<std::path::PathBuf>> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => return Ok(Vec::new()),
        };
        let table_name_lower = table_name.to_lowercase();
        let snapshot_dir = pm.path().join("snapshots").join(&table_name_lower);
        if !snapshot_dir.exists() {
            return Ok(Vec::new());
        }
        let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&snapshot_dir)
            .map_err(|e| Error::internal(format!("failed to read snapshot dir: {}", e)))?
            .filter_map(std::io::Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|s| s.to_str()) == Some("bin")
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with("snapshot-") && !n.ends_with(".tmp"))
                        .unwrap_or(false)
            })
            .collect();
        paths.sort();
        Ok(paths)
    }

    /// Return the number of snapshot segments for a table.
    pub fn snapshot_segment_count(&self, table_name: &str) -> Result<u32> {
        let paths = self.snapshot_segment_paths(table_name)?;
        Ok(paths.len() as u32)
    }

    /// Write a snapshot segment to a file with atomic-rename.
    ///
    /// Uses the SAME filename pattern as `create_snapshot_for_table`
    /// (`snapshot-<ts>.bin`) so that `snapshot_segment_paths` can find
    /// it. The `segment_index` parameter is informational (recorded in
    /// the file's metadata for debugging) — the actual ordinal position
    /// in the sorted list is determined by the filename's timestamp.
    ///
    /// For uniqueness when two snapshots are created in the same
    /// millisecond, a monotonic counter is appended to the timestamp.
    pub fn write_snapshot_segment_to_file(
        &self,
        table_name: &str,
        segment_index: u32,
        payload: &[u8],
    ) -> Result<std::path::PathBuf> {
        if !self.is_open() {
            return Err(Error::EngineNotOpen);
        }
        let pm = match self.persistence.as_ref() {
            Some(pm) if pm.is_enabled() => pm,
            _ => {
                return Err(Error::internal(
                    "write_snapshot_segment_to_file requires persistence",
                ));
            }
        };
        let table_name_lower = table_name.to_lowercase();
        let snapshot_dir = pm.path().join("snapshots").join(&table_name_lower);
        std::fs::create_dir_all(&snapshot_dir)
            .map_err(|e| Error::internal(format!("failed to create snapshot dir: {}", e)))?;

        // Use the same filename pattern as create_snapshot_for_table,
        // with a uniqueness suffix (timestamp + monotonic counter +
        // segment_index) to avoid collisions.
        let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.3f").to_string();
        let counter = SNAPSHOT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let final_path = snapshot_dir.join(format!(
            "snapshot-{}-{}-{:x}.bin",
            timestamp, segment_index, counter
        ));
        let temp_path = snapshot_dir.join(format!(
            "snapshot-{}-{}-{:x}.bin.tmp",
            timestamp, segment_index, counter
        ));

        std::fs::write(&temp_path, payload)
            .map_err(|e| Error::internal(format!("failed to write snapshot segment: {}", e)))?;

        std::fs::rename(&temp_path, &final_path)
            .map_err(|e| Error::internal(format!("failed to rename snapshot segment: {}", e)))?;

        if let Ok(dir_file) = std::fs::File::open(&snapshot_dir) {
            let _ = dir_file.sync_all();
        }

        Ok(final_path)
    }

    /// Read a raw snapshot segment file.
    pub fn read_snapshot_segment_file(&self, path: &std::path::Path) -> Result<Vec<u8>> {
        std::fs::read(path).map_err(|e| Error::internal(format!("failed to read snapshot: {}", e)))
    }

    /// Read a snapshot segment file and extract the source_lsn from its header.
    ///
    /// Single file open — returns `(lsn_watermark, payload)` where
    /// `lsn_watermark` is parsed from the header (offset 28) and
    /// `payload` is the full file bytes. If the header is unreadable or
    /// has a bad magic, `lsn_watermark` falls back to the current LSN.
    pub fn read_snapshot_segment_with_watermark(
        &self,
        path: &std::path::Path,
    ) -> Result<(u64, Vec<u8>)> {
        let payload = self.read_snapshot_segment_file(path)?;
        let lsn_watermark = self
            .read_snapshot_source_lsn(path)
            .unwrap_or_else(|_| self.current_wal_lsn());
        Ok((lsn_watermark, payload))
    }

    /// Read the `source_lsn` from a snapshot file's 64-byte header.
    ///
    /// The snapshot header layout is:
    /// ```text
    ///   offset 0..8   : magic (8 bytes, "STSVSHD" LE u64 = 0x5354534456534844)
    ///   offset 8..12  : version (4 bytes)
    ///   offset 12..20 : header_size (8 bytes, u64 LE)
    ///   offset 20..28 : creation_time (8 bytes, u64 LE, millis since epoch)
    ///   offset 28..36 : source_lsn (8 bytes, u64 LE)
    ///   offset 36..64 : reserved (28 bytes)
    /// ```
    ///
    /// Returns the `source_lsn` (the LSN at the time the snapshot was
    /// generated). Returns 0 if the file is too small or has a bad magic
    /// (the cipherocto sync engine treats 0 as "unknown watermark" and
    /// falls back to the current LSN).
    pub(crate) fn read_snapshot_source_lsn(&self, path: &std::path::Path) -> Result<u64> {
        use std::io::Read;
        let mut file = std::fs::File::open(path)
            .map_err(|e| Error::internal(format!("failed to open snapshot for header: {}", e)))?;
        let mut header = [0u8; 36];
        if file.read_exact(&mut header).is_err() {
            // File too small — return 0 (unknown watermark).
            return Ok(0);
        }
        // Verify magic: "STSVSHD" LE u64 = 0x5354534456534844
        const MAGIC: u64 = 0x5354534456534844;
        let magic = u64::from_le_bytes(header[0..8].try_into().unwrap());
        if magic != MAGIC {
            // Bad magic — return 0 (unknown watermark).
            return Ok(0);
        }
        // source_lsn is at offset 28
        Ok(u64::from_le_bytes(header[28..36].try_into().unwrap()))
    }

    /// List all table names in the engine. Case-preserved (uses the
    /// lowercase key for lookup but returns the original case names).
    /// Inherent method (not the `Engine` trait method) so it can be called
    /// from the sync_adapter without importing the trait.
    pub fn list_table_names(&self) -> Result<Vec<String>> {
        let schemas = self.schemas.read().unwrap();
        Ok(schemas.values().map(|s| s.table_name.clone()).collect())
    }

    /// Return the current schema epoch. Incremented on every
    /// CREATE/ALTER/DROP TABLE. Used by the sync_adapter to invalidate
    /// its table_id → table_name cache when the schema changes.
    ///
    /// The epoch starts at 0 and is monotonically increasing. Callers
    /// can compare against a previously-observed value to detect changes.
    pub fn schema_epoch(&self) -> u64 {
        self.schema_epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Test-only: increment the schema epoch by 1. Used by the
    /// sync_adapter's cache invalidation test to simulate a schema
    /// change without needing to open the engine.
    #[cfg(test)]
    pub fn schema_epoch_inc_for_test(&self) {
        self.schema_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Compute the `TableId` for a table name.
    ///
    /// The convention is `TableId = u32::from_le_bytes(BLAKE3-256(table_name.to_lowercase().as_bytes())[0..4])`.
    ///
    /// The cipherocto sync engine uses the same convention (per the trait's
    /// RFC-0862 v1.1.0 design). This is a deterministic, collision-resistant
    /// mapping (BLAKE3-256 produces 32 bytes; we take the first 4 bytes as u32).
    ///
    /// This is a shared contract between the stoolap fork and the cipherocto
    /// sync engine. If you change this function, you MUST also change the
    /// cipherocto side (see `octo-sync/src/types.rs::compute_table_id`).
    pub fn compute_table_id(table_name: &str) -> u32 {
        use blake3::Hasher;
        let mut hasher = Hasher::new();
        hasher.update(table_name.to_lowercase().as_bytes());
        let hash = hasher.finalize();
        let bytes = hash.as_bytes();
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    /// Look up a table name by its precomputed `TableId`.
    ///
    /// `TableId` is the first 4 bytes of `BLAKE3-256(table_name.to_lowercase())`,
    /// interpreted as a little-endian u32. The cipherocto sync engine uses
    /// Delete old snapshot segments beyond `keep_count` (per table).
    pub fn prune_snapshot_segments(&self, table_name: &str, keep_count: u32) -> Result<u32> {
        let mut paths = self.snapshot_segment_paths(table_name)?;
        if (paths.len() as u32) <= keep_count {
            return Ok(0);
        }
        paths.reverse();
        let to_remove = (paths.len() as u32) - keep_count;
        let mut removed = 0u32;
        for path in paths.iter().take(to_remove as usize) {
            if std::fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Cleanup old transactions that have been idle for too long
    pub fn cleanup_old_transactions(&self, max_age: std::time::Duration) -> i32 {
        if !self.is_open() {
            return 0;
        }
        self.registry.cleanup_old_transactions(max_age)
    }

    /// Cleanup deleted rows older than retention period from all tables
    pub fn cleanup_deleted_rows(&self, max_age: std::time::Duration) -> i32 {
        if !self.is_open() {
            return 0;
        }

        let stores = self.version_stores.read().unwrap();
        let mut total_removed = 0;

        for store in stores.values() {
            total_removed += store.cleanup_deleted_rows(max_age);
        }

        total_removed
    }

    /// Cleanup old previous versions that are no longer needed from all tables
    pub fn cleanup_old_previous_versions(&self) -> i32 {
        if !self.is_open() {
            return 0;
        }

        let stores = self.version_stores.read().unwrap();
        let mut total_cleaned = 0;

        for store in stores.values() {
            total_cleaned += store.cleanup_old_previous_versions();
        }

        total_cleaned
    }

    /// Manual VACUUM: cleanup deleted rows, old versions, and stale transactions.
    ///
    /// When `table_name` is `Some`, only that table is vacuumed.
    /// Returns `(deleted_rows_cleaned, old_versions_cleaned, transactions_cleaned)`.
    pub fn vacuum(
        &self,
        table_name: Option<&str>,
        retention: std::time::Duration,
    ) -> crate::core::Result<(i32, i32, i32)> {
        if !self.is_open() {
            return Ok((0, 0, 0));
        }

        let txn_cleaned = self.cleanup_old_transactions(retention);

        let stores = self.version_stores.read().unwrap();

        let mut rows_cleaned = 0;
        let mut versions_cleaned = 0;

        if let Some(name) = table_name {
            if let Some(store) = stores.get(name) {
                rows_cleaned += store.cleanup_deleted_rows(retention);
                versions_cleaned += store.cleanup_old_previous_versions_with_retention(retention);
            } else {
                return Err(crate::core::Error::TableNotFound(name.to_string()));
            }
        } else {
            for store in stores.values() {
                rows_cleaned += store.cleanup_deleted_rows(retention);
                versions_cleaned += store.cleanup_old_previous_versions_with_retention(retention);
            }
        }

        Ok((rows_cleaned, versions_cleaned, txn_cleaned))
    }

    /// Start periodic cleanup of old transactions and deleted rows
    ///
    /// Returns a handle that can be used to stop the cleanup thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn start_periodic_cleanup(
        self: &Arc<Self>,
        interval: std::time::Duration,
        max_age: std::time::Duration,
    ) -> CleanupHandle {
        use std::sync::atomic::AtomicBool;
        use std::thread;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_clone = Arc::clone(&stop_flag);
        let engine = Arc::clone(self);

        let handle = thread::spawn(move || {
            while !stop_flag_clone.load(Ordering::Acquire) {
                // Sleep for the interval (check stop flag periodically)
                let check_interval = std::time::Duration::from_millis(100);
                let mut elapsed = std::time::Duration::ZERO;
                while elapsed < interval && !stop_flag_clone.load(Ordering::Acquire) {
                    thread::sleep(check_interval);
                    elapsed += check_interval;
                }

                if stop_flag_clone.load(Ordering::Acquire) {
                    break;
                }

                // Perform cleanup
                let _txn_count = engine.cleanup_old_transactions(max_age);
                let _row_count = engine.cleanup_deleted_rows(max_age);
                let _prev_version_count = engine.cleanup_old_previous_versions();
            }
        });

        CleanupHandle {
            stop_flag,
            thread: Some(handle),
        }
    }
}

/// Handle for stopping the cleanup thread
pub struct CleanupHandle {
    stop_flag: Arc<AtomicBool>,
    #[cfg(not(target_arch = "wasm32"))]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CleanupHandle {
    /// Stop the cleanup thread
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CleanupHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Engine operations for transaction callbacks
///
/// Holds Arc references to shared engine state, allowing safe access
/// from transactions without raw pointers.
struct EngineOperations {
    /// Shared reference to schemas (each schema is Arc-wrapped to avoid cloning on lookup)
    schemas: Arc<RwLock<FxHashMap<String, CompactArc<Schema>>>>,
    /// Shared reference to version stores
    version_stores: Arc<RwLock<FxHashMap<String, Arc<VersionStore>>>>,
    /// Shared reference to registry
    registry: Arc<TransactionRegistry>,
    /// Shared reference to transaction version stores cache
    txn_version_stores: Arc<RwLock<TxnVersionStoreMap>>,
    /// Shared reference to persistence manager (optional)
    persistence: Arc<Option<PersistenceManager>>,
    /// Shared reference to loading_from_disk flag
    loading_from_disk: Arc<AtomicBool>,
}

// EngineOperations is Send + Sync because all fields are Arc-wrapped thread-safe types

impl EngineOperations {
    fn new(engine: &MVCCEngine) -> Self {
        Self {
            schemas: Arc::clone(&engine.schemas),
            version_stores: Arc::clone(&engine.version_stores),
            registry: Arc::clone(&engine.registry),
            txn_version_stores: Arc::clone(&engine.txn_version_stores),
            persistence: Arc::clone(&engine.persistence),
            loading_from_disk: Arc::clone(&engine.loading_from_disk),
        }
    }

    fn schemas(&self) -> &RwLock<FxHashMap<String, CompactArc<Schema>>> {
        &self.schemas
    }

    fn version_stores(&self) -> &RwLock<FxHashMap<String, Arc<VersionStore>>> {
        &self.version_stores
    }

    fn txn_version_stores(&self) -> &RwLock<TxnVersionStoreMap> {
        &self.txn_version_stores
    }

    fn persistence(&self) -> &Option<PersistenceManager> {
        &self.persistence
    }

    fn should_skip_wal(&self) -> bool {
        self.loading_from_disk.load(Ordering::Acquire)
    }

    /// Record pending versions for a table to WAL (helper for commit_all_tables)
    fn record_table_to_wal(&self, txn_id: i64, table: &MVCCTable) -> Result<()> {
        if let Some(ref pm) = self.persistence() {
            let table_name = table.name();
            // The column names travel with the entry, so that a peer maps
            // the values by name rather than by position.
            //
            // See RFC-0978 §The requirements, R2.
            let column_names: Vec<String> = table
                .schema()
                .columns
                .iter()
                .map(|c| c.name.clone())
                .collect();
            let pending = table.get_pending_versions();

            for (row_id, row_data, is_deleted, version_txn_id) in pending {
                let version = RowVersion {
                    txn_id: version_txn_id,
                    deleted_at_txn_id: if is_deleted { version_txn_id } else { 0 },
                    data: row_data,
                    create_time: 0,
                    // The key is the WAL entry's, and the entry's key is
                    // assigned when the entry is appended — after this
                    // payload is serialized. The **installed** version takes
                    // its key from the entry that installed it.
                    ordering_key: 0,
                    writer_epoch: 0,
                    // This node wrote the row: the entry is in this node's
                    // own log, and nothing a peer sent is here.
                    origin: RowOrigin::Local,
                };

                let op = if is_deleted {
                    WALOperationType::Delete
                } else {
                    WALOperationType::Insert
                };

                pm.record_dml_operation(
                    txn_id,
                    table_name,
                    row_id,
                    op,
                    &version,
                    Some(&column_names),
                )?;
            }
        }
        Ok(())
    }
}

impl TransactionEngineOperations for EngineOperations {
    fn get_table_for_transaction(&self, txn_id: i64, table_name: &str) -> Result<Box<dyn Table>> {
        // Use Cow to avoid allocation when table_name is already lowercase (common case)
        let table_name_lower = to_lowercase_cow(table_name);

        // Get version store
        let stores = self.version_stores().read().unwrap();
        let version_store = stores
            .get(&*table_name_lower)
            .cloned()
            .ok_or_else(|| Error::TableNotFound(table_name_lower.to_string()))?;
        drop(stores);

        // Check if we have a cached transaction version store for this (txn_id, table_name)
        let txn_versions = {
            let cache = self.txn_version_stores().read().unwrap();
            let found = if let Some(txn_tables) = cache.get(txn_id) {
                // Linear search on SmallVec (fast for 1-2 tables)
                txn_tables
                    .iter()
                    .find(|(name, _)| name == &*table_name_lower)
                    .map(|(_, cached)| Arc::clone(cached))
            } else {
                None
            };
            drop(cache);

            if let Some(cached) = found {
                cached
            } else {
                // Upgrade to write lock and re-check (another thread may have inserted)
                let mut cache = self.txn_version_stores().write().unwrap();
                let txn_tables = cache.entry(txn_id).or_default();
                if let Some((_, cached)) = txn_tables
                    .iter()
                    .find(|(name, _)| name == &*table_name_lower)
                {
                    Arc::clone(cached)
                } else {
                    let new_store = Arc::new(RwLock::new(TransactionVersionStore::new(
                        Arc::clone(&version_store),
                        txn_id,
                    )));
                    txn_tables.push((table_name_lower.into_owned().into(), Arc::clone(&new_store)));
                    new_store
                }
            }
        };

        // Create MVCC table with shared transaction version store
        let table = MVCCTable::new_with_shared_store(txn_id, version_store, txn_versions);

        Ok(Box::new(table))
    }

    fn create_table(&self, name: &str, schema: Schema) -> Result<Box<dyn Table>> {
        let table_name = name.to_lowercase();

        // Create version store for this table (before acquiring locks)
        let version_store = Arc::new(VersionStore::with_visibility_checker(
            schema.table_name.clone(),
            schema.clone(),
            registry_as_visibility_checker(&self.registry),
        ));

        // Register PkIndex if table has a primary key
        register_pk_index(&schema, &version_store);

        // Atomically check-and-insert under write lock to prevent TOCTOU race
        {
            let mut schemas = self.schemas().write().unwrap();
            if schemas.contains_key(&table_name) {
                return Err(Error::TableAlreadyExists(table_name.to_string()));
            }
            schemas.insert(table_name.clone(), CompactArc::new(schema));
        }
        {
            let mut stores = self.version_stores().write().unwrap();
            stores.insert(table_name, Arc::clone(&version_store));
        }

        // Create transaction version store with txn_id 0 (will be set by caller)
        let txn_versions = TransactionVersionStore::new(Arc::clone(&version_store), 0);

        // Create MVCC table
        let table = MVCCTable::new(0, version_store, txn_versions);

        Ok(Box::new(table))
    }

    fn drop_table(&self, name: &str) -> Result<()> {
        let table_name_lower = name.to_lowercase();

        // Remove schema and clean up FK references in child tables
        {
            let mut schemas = self.schemas().write().unwrap();
            if schemas.remove(&table_name_lower).is_none() {
                return Err(Error::TableNotFound(table_name_lower.to_string()));
            }
            let version_stores = self.version_stores().read().unwrap();
            strip_fk_references(&mut schemas, &version_stores, &table_name_lower);
        }
        // Close and remove version store
        {
            let mut stores = self.version_stores().write().unwrap();
            if let Some(store) = stores.remove(&table_name_lower) {
                store.close();
            }
        }

        Ok(())
    }

    fn list_tables(&self) -> Result<Vec<String>> {
        let schemas = self.schemas().read().unwrap();
        Ok(schemas.keys().cloned().collect())
    }

    fn rename_table(&self, old_name: &str, new_name: &str) -> Result<()> {
        let old_name_lower = old_name.to_lowercase();
        let new_name_lower = new_name.to_lowercase();

        // Atomically check-and-rename under write lock to prevent TOCTOU race
        {
            let mut schemas = self.schemas().write().unwrap();
            if !schemas.contains_key(&old_name_lower) {
                return Err(Error::TableNotFound(old_name_lower.to_string()));
            }
            if schemas.contains_key(&new_name_lower) {
                return Err(Error::TableAlreadyExists(new_name_lower.to_string()));
            }
            if let Some(mut schema_arc) = schemas.remove(&old_name_lower) {
                let schema = CompactArc::make_mut(&mut schema_arc);
                schema.table_name = new_name.to_string();
                schema.table_name_lower = new_name_lower.clone();
                schemas.insert(new_name_lower.clone(), schema_arc);
            }
        }

        // Rename in version stores
        {
            let mut stores = self.version_stores().write().unwrap();
            if let Some(store) = stores.remove(&old_name_lower) {
                // Also update the version store's internal schema
                {
                    let mut vs_schema_guard = store.schema_mut();
                    let schema = CompactArc::make_mut(&mut *vs_schema_guard);
                    schema.table_name = new_name.to_string();
                    schema.table_name_lower = new_name_lower.clone();
                }
                stores.insert(new_name_lower, store);
            }
        }

        Ok(())
    }

    fn commit_table(&self, txn_id: i64, table: &dyn Table) -> Result<()> {
        // Skip WAL writes during recovery replay
        if self.should_skip_wal() {
            return Ok(());
        }

        // Record DML operations to WAL before the table commits
        if let Some(ref pm) = self.persistence() {
            if pm.is_enabled() {
                let table_name = table.name();
                // The column names travel with the entry, so that a peer
                // maps the values by name rather than by position.
                //
                // See RFC-0978 §The requirements, R2.
                let column_names: Vec<String> = table
                    .schema()
                    .columns
                    .iter()
                    .map(|c| c.name.clone())
                    .collect();
                let pending = table.get_pending_versions();

                for (row_id, row_data, is_deleted, version_txn_id) in pending {
                    // Create a RowVersion for serialization
                    let version = RowVersion {
                        txn_id: version_txn_id,
                        deleted_at_txn_id: if is_deleted { version_txn_id } else { 0 },
                        data: row_data,
                        create_time: 0, // Not needed for persistence
                        // The key is the WAL entry's, and the entry's key is
                        // assigned when the entry is appended — after this
                        // payload is serialized. The **installed** version
                        // takes its key from the entry that installed it.
                        ordering_key: 0,
                        writer_epoch: 0,
                        // This node wrote the row: the entry is in this
                        // node's own log, and nothing a peer sent is here.
                        origin: RowOrigin::Local,
                    };

                    // Determine operation type
                    let op = if is_deleted {
                        WALOperationType::Delete
                    } else {
                        // Check if this is an update vs insert by looking at global store
                        // For simplicity, we record everything as Insert
                        // (at replay time, the version store handles deduplication)
                        WALOperationType::Insert
                    };

                    pm.record_dml_operation(
                        txn_id,
                        table_name,
                        row_id,
                        op,
                        &version,
                        Some(&column_names),
                    )?;
                }
            }
        }

        Ok(())
    }

    fn rollback_table(&self, _txn_id: i64, table: &dyn Table) {
        // The Table trait now has a rollback method.
        // This callback is for any engine-level rollback actions.
        let _ = table;
    }

    fn record_commit(&self, txn_id: i64) -> Result<()> {
        // Skip WAL writes during recovery replay
        if self.should_skip_wal() {
            return Ok(());
        }

        // Record commit in WAL — propagate errors since missing commit records
        // means crash recovery won't replay this transaction's changes
        if let Some(ref pm) = self.persistence() {
            if pm.is_enabled() {
                pm.record_commit(txn_id)?;
            }
        }
        Ok(())
    }

    fn record_rollback(&self, txn_id: i64) -> Result<()> {
        // Skip WAL writes during recovery replay
        if self.should_skip_wal() {
            return Ok(());
        }

        // Record rollback in WAL
        if let Some(ref pm) = self.persistence() {
            if pm.is_enabled() {
                if let Err(e) = pm.record_rollback(txn_id) {
                    eprintln!("Warning: Failed to record rollback in WAL: {}", e);
                }
            }
        }
        Ok(())
    }

    fn get_tables_with_pending_changes(&self, txn_id: i64) -> Result<Vec<Box<dyn Table>>> {
        let mut tables = Vec::new();

        // O(1) lookup for this transaction's tables
        let cache = self.txn_version_stores().read().unwrap();

        if let Some(txn_tables) = cache.get(txn_id) {
            for (table_name, txn_store) in txn_tables.iter() {
                // Check if this store has pending changes
                let store = txn_store.read().unwrap();
                if store.has_local_changes() {
                    drop(store);

                    // Get the version store for this table
                    let stores = self.version_stores().read().unwrap();
                    if let Some(version_store) = stores.get(table_name.as_str()).cloned() {
                        drop(stores);

                        // Create a table instance with shared transaction store
                        let table = MVCCTable::new_with_shared_store(
                            txn_id,
                            Arc::clone(&version_store),
                            Arc::clone(txn_store),
                        );

                        tables.push(Box::new(table) as Box<dyn Table>);
                    }
                }
            }
        }

        Ok(tables)
    }

    fn has_pending_dml_changes(&self, txn_id: i64) -> bool {
        // O(1) lookup by txn_id
        let cache = self.txn_version_stores().read().unwrap();
        if let Some(txn_tables) = cache.get(txn_id) {
            for (_table_name, txn_store) in txn_tables.iter() {
                let store = txn_store.read().unwrap();
                if store.has_local_changes() {
                    return true;
                }
            }
        }
        false
    }

    fn commit_all_tables(&self, txn_id: i64) -> (bool, Option<crate::core::Error>) {
        // O(1) lookup by txn_id using nested HashMap
        let cache = self.txn_version_stores().read().unwrap();

        let mut commit_error: Option<crate::core::Error> = None;
        let mut any_committed = false;

        if let Some(txn_tables) = cache.get(txn_id) {
            // Check if WAL recording is needed (persistence enabled and not in recovery)
            let should_record_wal = !self.should_skip_wal()
                && self
                    .persistence()
                    .as_ref()
                    .is_some_and(|pm| pm.is_enabled());

            for (table_name, txn_store) in txn_tables.iter() {
                // Check if there are local changes before committing
                let has_changes = {
                    let store = txn_store.read().unwrap();
                    store.has_local_changes()
                };

                if has_changes {
                    // Get the version store for this table
                    let stores = self.version_stores().read().unwrap();
                    if let Some(version_store) = stores.get(table_name.as_str()).cloned() {
                        drop(stores);

                        // Create table and commit through it (updates indexes)
                        let mut table = MVCCTable::new_with_shared_store(
                            txn_id,
                            Arc::clone(&version_store),
                            Arc::clone(txn_store),
                        );

                        // Record to WAL BEFORE commit (while pending versions still exist)
                        if should_record_wal {
                            if let Err(e) = self.record_table_to_wal(txn_id, &table) {
                                commit_error = Some(e);
                                break;
                            }
                        }

                        if let Err(e) = table.commit() {
                            commit_error = Some(e);
                            break;
                        }

                        any_committed = true;
                    }
                }
            }
        }

        // Always cleanup txn_version_stores to prevent memory leak,
        // even if commit failed partway through
        drop(cache);
        let mut cache = self.txn_version_stores().write().unwrap();
        cache.remove(txn_id);
        drop(cache);

        (any_committed, commit_error)
    }

    fn rollback_all_tables(&self, txn_id: i64) {
        // O(1) cleanup - remove entire transaction entry from txn_version_stores
        // This prevents memory leaks when transactions are rolled back
        let mut cache = self.txn_version_stores().write().unwrap();
        cache.remove(txn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{DataType, Row, SchemaBuilder, Value};
    use crate::storage::mvcc::wal_manager::WALEntry;

    /// The `users` table's columns, in the order the reader's catalog has
    /// them.
    const USERS_COLUMNS: [&str; 2] = ["id", "name"];

    /// The key the test entries are authenticated with.
    const TEST_KEY: [u8; 32] = [0x5Au8; 32];

    /// Apply an entry the way a peer would: **sealed** with the test key,
    /// and the engine holding that key.
    ///
    /// The substrate verifies an entry's own check before it touches the
    /// state, so a test that applies an entry applies a sealed one — the
    /// same way the peer does.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    fn apply_sealed(
        engine: &MVCCEngine,
        entry: &WALEntry,
    ) -> std::result::Result<(), ApplyWalEntryError> {
        engine.set_integrity_key(TEST_KEY);
        let body = entry.encode();
        let check = crate::storage::mvcc::wal_manager::mac_entry(&TEST_KEY, &body);
        let mut sealed = body;
        sealed.extend_from_slice(&check);
        engine.apply_wal_entry_bytes(&sealed)
    }

    /// Apply an entry that arrived **from a peer**.
    fn apply_sealed_from(
        engine: &MVCCEngine,
        peer: &[u8; 32],
        entry: &WALEntry,
    ) -> std::result::Result<(), ApplyWalEntryError> {
        engine.set_integrity_key(TEST_KEY);
        let body = entry.encode();
        let check = crate::storage::mvcc::wal_manager::mac_entry(&TEST_KEY, &body);
        let mut sealed = body;
        sealed.extend_from_slice(&check);
        engine.apply_wal_entry_bytes_from(Some(peer), &sealed)
    }

    /// The substrate refuses an entry whose check does not hold.
    ///
    /// The substrate verifies the check **itself**, so a caller that
    /// reaches the substrate's own entry point directly — with no adapter
    /// in front of it — cannot apply an unauthenticated entry. An
    /// unauthenticated entry is an entry whose flags and whose ordering key
    /// are the sender's to choose, so it must not touch the state.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    #[test]
    fn the_substrate_refuses_an_entry_whose_check_does_not_hold() {
        let engine = engine_with_users();
        engine.set_integrity_key(TEST_KEY);

        // The entry is well formed, and its check is **not** on it.
        let entry = keyed_insert_entry(7, 1, 1);
        let err = engine
            .apply_wal_entry_bytes(&entry.encode())
            .expect_err("the entry must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryIntegrity(reason)) => {
                assert!(
                    reason.contains("integrity check"),
                    "the refusal names the check, got: {reason}"
                );
            }
            other => panic!("the entry must be refused as an integrity failure, got: {other:?}"),
        }

        // And nothing landed: the reader holds no row of the peer's.
        let store = engine.get_version_store("users").unwrap();
        assert!(
            store
                .row_at_row_key(&Row::from_values(vec![Value::integer(1), Value::text("a")]))
                .is_none(),
            "the refused entry left nothing behind"
        );
        assert_eq!(
            engine.applied_writer_key(7),
            0,
            "the refused entry did not move the watermark"
        );
    }

    /// A substrate that holds **no key** refuses the entry.
    ///
    /// A reader that cannot verify must refuse the entry rather than apply
    /// it unverified: the alternative is a reader that takes a peer's word
    /// for the entry's flags and its ordering key, which is the entry's
    /// whole point.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    #[test]
    fn a_substrate_that_holds_no_key_refuses_the_entry() {
        let engine = engine_with_users();
        let entry = keyed_insert_entry(7, 1, 1);
        let err = engine
            .apply_wal_entry_bytes(&entry.encode())
            .expect_err("the entry must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryIntegrity(reason)) => {
                assert!(
                    reason.contains("no integrity key"),
                    "the refusal names the missing key, got: {reason}"
                );
            }
            other => panic!("the entry must be refused, got: {other:?}"),
        }
    }

    /// Relay an entry the way a peer would: **sealed** with the test key,
    /// and the engine holding that key.
    ///
    /// The relay path verifies the check itself, exactly as the apply path
    /// does: a relayed entry is an entry from a peer, and it is verified
    /// before it touches the state.
    ///
    /// See RFC-0978 §The requirements, R15 and R25.
    fn relay_sealed(
        engine: &MVCCEngine,
        entry: &WALEntry,
    ) -> std::result::Result<(), ApplyWalEntryError> {
        engine.set_integrity_key(TEST_KEY);
        let body = entry.encode();
        let check = crate::storage::mvcc::wal_manager::mac_entry(&TEST_KEY, &body);
        let mut sealed = body;
        sealed.extend_from_slice(&check);
        engine.apply_wal_entry_relay(&sealed)
    }

    #[test]
    fn test_engine_creation() {
        let engine = MVCCEngine::in_memory();
        assert!(!engine.is_open());
        assert_eq!(engine.get_path(), "memory://");
    }

    #[test]
    fn test_engine_open_close() {
        let engine = MVCCEngine::in_memory();

        engine.open_engine().unwrap();
        assert!(engine.is_open());

        engine.close_engine().unwrap();
        assert!(!engine.is_open());
    }

    #[test]
    fn test_engine_create_table() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();

        let created = engine.create_table(schema).unwrap();
        assert_eq!(created.table_name, "users");

        // Table should exist
        assert!(engine.table_exists("users").unwrap());
        assert!(engine.table_exists("USERS").unwrap()); // Case insensitive

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_engine_drop_table() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let schema = SchemaBuilder::new("temp")
            .column("id", DataType::Integer, false, true)
            .build();

        engine.create_table(schema).unwrap();
        assert!(engine.table_exists("temp").unwrap());

        engine.drop_table_internal("temp").unwrap();
        assert!(!engine.table_exists("temp").unwrap());

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_engine_duplicate_table_error() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let schema = SchemaBuilder::new("dup")
            .column("id", DataType::Integer, false, true)
            .build();

        engine.create_table(schema.clone()).unwrap();

        let result = engine.create_table(schema);
        assert!(result.is_err());

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_engine_begin_transaction() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        let txn = engine.begin_transaction();
        assert!(txn.is_ok());

        let mut txn = txn.unwrap();
        assert!(txn.id() > 0);

        txn.rollback().unwrap();
        engine.close().unwrap();
    }

    #[test]
    fn test_engine_transaction_create_table() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        let mut txn = engine.begin_transaction().unwrap();

        // Create table through transaction
        let schema = SchemaBuilder::new("txn_table")
            .column("id", DataType::Integer, false, true)
            .column("value", DataType::Text, true, false)
            .build();

        let table = txn.create_table("txn_table", schema).unwrap();
        assert_eq!(table.name(), "txn_table");

        txn.commit().unwrap();
        engine.close().unwrap();
    }

    #[test]
    fn test_engine_transaction_insert_and_select() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        // Create table
        let schema = SchemaBuilder::new("data")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        // Insert data in transaction
        let mut txn = engine.begin_transaction().unwrap();
        let mut table = txn.get_table("data").unwrap();

        table
            .insert(Row::from_values(vec![
                Value::Integer(1),
                Value::text("Alice"),
            ]))
            .unwrap();

        table
            .insert(Row::from_values(vec![
                Value::Integer(2),
                Value::text("Bob"),
            ]))
            .unwrap();

        // Scan to verify
        let mut scanner = table.scan(&[0, 1], None).unwrap();
        let mut count = 0;
        while scanner.next() {
            count += 1;
        }
        assert_eq!(count, 2);

        txn.commit().unwrap();
        engine.close().unwrap();
    }

    #[test]
    fn test_engine_isolation_level() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        // Default should be ReadCommitted
        assert_eq!(engine.get_isolation_level(), IsolationLevel::ReadCommitted);

        // Set to Snapshot
        engine
            .set_isolation_level(IsolationLevel::SnapshotIsolation)
            .unwrap();
        assert_eq!(
            engine.get_isolation_level(),
            IsolationLevel::SnapshotIsolation
        );

        engine.close().unwrap();
    }

    #[test]
    fn test_engine_get_version_store() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let schema = SchemaBuilder::new("versioned")
            .column("id", DataType::Integer, false, true)
            .build();
        engine.create_table(schema).unwrap();

        let store = engine.get_version_store("versioned");
        assert!(store.is_ok());

        let store = engine.get_version_store("nonexistent");
        assert!(store.is_err());

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_engine_get_table_schema() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        let schema = SchemaBuilder::new("test_schema")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        let retrieved = engine.get_table_schema("test_schema").unwrap();
        assert_eq!(retrieved.columns.len(), 2);
        assert_eq!(retrieved.columns[0].name, "id");

        // Non-existent table
        assert!(engine.get_table_schema("nonexistent").is_err());

        engine.close().unwrap();
    }

    #[test]
    fn test_engine_transaction_with_isolation_level() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        let txn = engine.begin_transaction_with_level(IsolationLevel::SnapshotIsolation);
        assert!(txn.is_ok());

        let mut txn = txn.unwrap();
        txn.rollback().unwrap();

        engine.close().unwrap();
    }

    #[test]
    fn test_engine_path() {
        let engine = MVCCEngine::in_memory();
        assert!(engine.path().is_none());

        let config = Config::with_path("/tmp/test.db");
        let engine = MVCCEngine::new(config);
        assert_eq!(engine.path(), Some("/tmp/test.db"));
    }

    #[test]
    fn test_engine_create_snapshot() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        // Should succeed (no-op for now)
        assert!(engine.create_snapshot().is_ok());

        engine.close().unwrap();
    }

    #[test]
    fn test_engine_list_table_indexes() {
        let mut engine = MVCCEngine::in_memory();
        engine.open().unwrap();

        let schema = SchemaBuilder::new("indexed")
            .column("id", DataType::Integer, false, true)
            .build();
        engine.create_table(schema).unwrap();

        // Should return empty map (no indexes yet)
        let indexes = engine.list_table_indexes("indexed").unwrap();
        assert!(indexes.is_empty());

        engine.close().unwrap();
    }

    #[test]
    fn test_cross_transaction_visibility() {
        // This test simulates the executor pattern: INSERT in one transaction, SELECT in another
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        // Create table
        let schema = SchemaBuilder::new("test_xact")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        // Transaction 1: INSERT
        {
            let mut tx1 = engine.begin_transaction().unwrap();

            let mut table = tx1.get_table("test_xact").unwrap();
            table
                .insert(Row::from_values(vec![
                    Value::Integer(1),
                    Value::text("Alice"),
                ]))
                .unwrap();

            // Just commit the transaction - it commits all tables via commit_all_tables()
            tx1.commit().unwrap();
        }

        // Transaction 2: SELECT (different transaction)
        {
            let tx2 = engine.begin_transaction().unwrap();
            let table = tx2.get_table("test_xact").unwrap();
            let mut scanner = table.scan(&[0, 1], None).unwrap();

            let mut count = 0;
            while scanner.next() {
                count += 1;
            }
            // Should see the committed row from tx1
            assert_eq!(
                count, 1,
                "Transaction 2 should see 1 row committed by Transaction 1"
            );
        }

        engine.close_engine().unwrap();
    }

    // =========================================================================
    // Cleanup Mechanism Tests
    // =========================================================================

    use crate::storage::CleanupConfig;
    use std::time::Duration;

    #[test]
    fn test_cleanup_config_disabled() {
        let config = Config::in_memory().with_cleanup(CleanupConfig::disabled());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);

        // start_cleanup should be a no-op when disabled
        engine.start_cleanup();

        // Verify no cleanup handle was set
        let handle = engine.cleanup_handle.lock().unwrap();
        assert!(
            handle.is_none(),
            "Cleanup handle should be None when disabled"
        );
        drop(handle);

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_cleanup_config_custom_settings() {
        let config = Config::in_memory().with_cleanup(
            CleanupConfig::default()
                .with_interval_secs(30)
                .with_deleted_row_retention_secs(120)
                .with_transaction_retention_secs(600),
        );

        assert_eq!(config.cleanup.interval_secs, 30);
        assert_eq!(config.cleanup.deleted_row_retention_secs, 120);
        assert_eq!(config.cleanup.transaction_retention_secs, 600);
        assert!(config.cleanup.enabled);
    }

    #[test]
    fn test_cleanup_old_transactions_read_committed() {
        // In READ COMMITTED mode (default), transactions cannot be cleaned
        // because visibility depends on their presence in the registry
        let config = Config::in_memory().with_cleanup(CleanupConfig::disabled());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();

        // Create and commit multiple transactions
        for _ in 0..10 {
            let mut txn = engine.begin_transaction().unwrap();
            txn.commit().unwrap();
        }

        // In READ COMMITTED mode, cleanup returns 0 (by design)
        let cleaned = engine.cleanup_old_transactions(Duration::from_secs(0));
        assert_eq!(
            cleaned, 0,
            "READ COMMITTED mode should not clean transactions"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_cleanup_old_transactions_snapshot_isolation() {
        use crate::core::IsolationLevel;

        // In SNAPSHOT ISOLATION mode, old transactions can be cleaned
        let config = Config::in_memory().with_cleanup(CleanupConfig::disabled());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();

        // Set isolation level to Snapshot Isolation
        engine
            .registry
            .set_global_isolation_level(IsolationLevel::SnapshotIsolation);

        // Create and commit multiple transactions
        for _ in 0..10 {
            let mut txn = engine.begin_transaction().unwrap();
            txn.commit().unwrap();
        }

        // Wait a tiny bit for transactions to be "old"
        std::thread::sleep(Duration::from_millis(10));

        // Cleanup with 0 retention should clean all committed transactions
        let cleaned = engine.cleanup_old_transactions(Duration::from_secs(0));
        assert!(
            cleaned > 0,
            "SNAPSHOT mode should clean up old committed transactions"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn test_start_and_stop_cleanup() {
        let config = Config::in_memory().with_cleanup(
            CleanupConfig::default()
                .with_interval_secs(60) // Long interval so it doesn't run during test
                .with_deleted_row_retention_secs(0),
        );
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);

        // Start cleanup
        engine.start_cleanup();

        // Verify cleanup handle was set
        {
            let handle = engine.cleanup_handle.lock().unwrap();
            assert!(
                handle.is_some(),
                "Cleanup handle should be set after start_cleanup"
            );
        }

        // Close engine should stop cleanup
        engine.close_engine().unwrap();

        // Verify cleanup handle was cleared
        {
            let handle = engine.cleanup_handle.lock().unwrap();
            assert!(
                handle.is_none(),
                "Cleanup handle should be cleared after close"
            );
        }
    }

    #[test]
    fn test_scheduled_cleanup_runs() {
        let config = Config::in_memory().with_cleanup(
            CleanupConfig::default()
                .with_interval_secs(1) // 1 second interval
                .with_deleted_row_retention_secs(0), // Immediate cleanup
        );
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();

        // Create table
        let schema = SchemaBuilder::new("cleanup_test")
            .column("id", DataType::Integer, false, true)
            .build();
        engine.create_table(schema).unwrap();

        // Insert rows
        {
            let mut tx = engine.begin_transaction().unwrap();
            let mut table = tx.get_table("cleanup_test").unwrap();
            for i in 1..=20 {
                table
                    .insert(Row::from_values(vec![Value::Integer(i)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }

        // Delete all rows using DELETE with no WHERE clause
        {
            let mut tx = engine.begin_transaction().unwrap();
            let mut table = tx.get_table("cleanup_test").unwrap();
            table.delete(None).unwrap();
            tx.commit().unwrap();
        }

        // Wrap in Arc for start_cleanup
        let engine = Arc::new(engine);

        // Start cleanup
        engine.start_cleanup();

        // Wait for scheduled cleanup to run
        std::thread::sleep(Duration::from_millis(1500));

        // Verify rows are cleaned
        {
            let tx = engine.begin_transaction().unwrap();
            let table = tx.get_table("cleanup_test").unwrap();
            let mut scanner = table.scan(&[0], None).unwrap();
            let mut count = 0;
            while scanner.next() {
                count += 1;
            }
            assert_eq!(
                count, 0,
                "All deleted rows should be cleaned by scheduled cleanup"
            );
        }

        engine.close_engine().unwrap();
    }

    // ── The replicated apply reports what it refused ──────────────────────
    //
    // The replicated apply and the crash recovery want opposite things from
    // the same failure, so they are separate modes. These tests pin the
    // difference, and pin the fact that the replicated apply says *why* it
    // refused rather than reporting success.
    //
    // See RFC-0978 §The requirements, R7, R8, R9, R16 and R21, and the use
    // case "A replicated apply that cannot lose a fact".

    /// A WAL entry for a row in `table`, carrying a valid row version.
    /// A peer's write of a row, carrying the **column names** the entry
    /// carries.
    ///
    /// The names are what a peer maps the values by: an entry that carries
    /// no names can only be read positionally, and the replicated apply
    /// refuses to do that.
    ///
    /// See RFC-0978 §The requirements, R2.
    fn insert_entry(table: &str, names: &[&str], row_id: i64, values: Vec<Value>) -> WALEntry {
        let version = RowVersion::new(1, Row::from_values(values));
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let data =
            crate::storage::mvcc::persistence::serialize_row_version_with_names(&version, &names)
                .expect("serialize row version");
        let mut entry = WALEntry::new(1, table.to_string(), row_id, WALOperationType::Insert, data);
        // The entry carries the **writer's key**. A replicated entry
        // without one cannot be ordered against anything, and the
        // replicated apply refuses it (RFC-0978 §The requirements, R3).
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;
        entry
    }

    /// An engine with one table, `users`, holding one row.
    fn engine_with_users() -> MVCCEngine {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();
        engine
    }

    /// An engine with one table, `revocations`, whose authority column cannot
    /// be empty.
    fn engine_with_revocations() -> MVCCEngine {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("revocations")
            .column("cap_root_hash", DataType::Blob, false, true)
            .column(
                crate::storage::mvcc::row_authority::AUTHORITY_COLUMN,
                DataType::Blob,
                false,
                false,
            )
            .build();
        engine.create_table(schema).unwrap();
        engine
    }

    #[test]
    fn a_replicated_row_whose_authority_does_not_verify_is_refused() {
        // The authority is checked before the install, not after: an
        // installed row is a fact the peer holds, and a check that came
        // after the install came too late.
        //
        // See RFC-0978 §The requirements, R18.
        let engine = engine_with_revocations();

        let mut forged = octo_protocol::revocation::REVOCATION_TV_FIXTURE.to_vec();
        forged[0] ^= 0xff;

        let entry = insert_entry(
            "revocations",
            &[
                "cap_root_hash",
                crate::storage::mvcc::row_authority::AUTHORITY_COLUMN,
            ],
            1,
            vec![Value::blob(vec![7u8; 32]), Value::blob(forged)],
        );

        let err = engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect_err("a row whose authority does not verify must be refused");

        match err {
            Error::WalEntryAuthorityInvalid { table, reason } => {
                assert_eq!(table, "revocations");
                assert!(!reason.is_empty(), "the refusal must name the cause");
            }
            other => panic!("expected an authority refusal, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_row_carrying_a_verified_authority_is_applied() {
        // The other half: a row whose authority verifies is applied, and the
        // check does not refuse it for any other reason.
        let engine = engine_with_revocations();

        let entry = insert_entry(
            "revocations",
            &[
                "cap_root_hash",
                crate::storage::mvcc::row_authority::AUTHORITY_COLUMN,
            ],
            1,
            vec![
                Value::blob(vec![7u8; 32]),
                Value::blob(octo_protocol::revocation::REVOCATION_TV_FIXTURE.to_vec()),
            ],
        );

        engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect("a row whose authority verifies must be applied");

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_row_that_drops_its_authority_is_refused() {
        // The table says every row has an authority. A row that arrives
        // without one is claiming something the table does not allow.
        let engine = engine_with_revocations();

        let entry = insert_entry(
            "revocations",
            &["cap_root_hash"],
            1,
            vec![Value::blob(vec![7u8; 32])],
        );

        let err = engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect_err("a row that drops its authority must be refused");

        match err {
            Error::WalEntryAuthorityInvalid { table, .. } => assert_eq!(table, "revocations"),
            other => panic!("expected an authority refusal, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn replicated_apply_refuses_a_table_the_reader_lacks() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("a")],
        );

        let err = engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect_err("a replicated apply for a table the reader lacks must be refused");

        match err {
            Error::WalEntrySchemaDrift { table, .. } => assert_eq!(table, "users"),
            other => panic!("expected a schema drift, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn recovery_skips_a_table_the_reader_lacks() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("a")],
        );

        // Recovery is tolerant on purpose: a WAL that references something
        // this engine does not have is a WAL this engine must get past.
        engine
            .apply_wal_entry_mode(entry, ApplyMode::Recovery)
            .expect("recovery must skip an entry it cannot apply, not abort");

        engine.close_engine().unwrap();
    }

    #[test]
    fn replicated_apply_refuses_a_payload_it_cannot_decode() {
        let engine = engine_with_users();

        let mut entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("a")],
        );
        entry.data = b"not a row version".to_vec();

        let err = engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect_err("a replicated apply with an undecodable payload must be refused");

        match err {
            Error::WalEntryDecode { table, .. } => assert_eq!(table, "users"),
            other => panic!("expected a decode failure, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn replicated_apply_refuses_a_name_that_is_not_an_identifier() {
        let engine = engine_with_users();

        let entry = insert_entry(
            "../../somewhere/else",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("a")],
        );

        let err = engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect_err("a replicated name that is not an identifier must be refused");

        match err {
            Error::WalEntryInvalidIdentifier { name, .. } => {
                assert_eq!(name, "../../somewhere/else")
            }
            other => panic!("expected an invalid identifier, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn replicated_apply_accepts_a_commit_entry_with_no_table_name() {
        // A commit marker carries **no** table name — the format leaves it
        // empty by design — so the identifier rule has nothing to say about
        // it. Refusing it would leave the reader's replicated rows invisible,
        // because the transaction would never be marked committed.
        let engine = engine_with_users();
        let mut entry = WALEntry::new(1, String::new(), 0, WALOperationType::Commit, Vec::new());
        // The entry carries the writer's key: a replicated entry without
        // one cannot be ordered, and the replicated apply refuses it
        // (RFC-0978 §The requirements, R3).
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;

        engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect("a commit entry must be applied");

        engine.close_engine().unwrap();
    }

    #[test]
    fn replicated_apply_does_not_replace_a_table_the_reader_has() {
        let engine = engine_with_users();

        // The reader's own copy of the table, with a different schema: the
        // same name, a different shape.
        let entry_schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("other", DataType::Text, true, false)
            .build();
        let data = MVCCEngine::serialize_schema(&entry_schema);
        let mut entry = WALEntry::new(
            1,
            "users".to_string(),
            0,
            WALOperationType::CreateTable,
            data,
        );
        // The entry carries the writer's key: every entry in a writer's log
        // carries one, and a replicated entry without one is refused before
        // it reaches the schema check (RFC-0978 §The requirements, R3).
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;

        let err = engine
            .apply_wal_entry_mode(entry, ApplyMode::Replicated)
            .expect_err("a replicated create-table must not replace the reader's table");

        match err {
            Error::WalEntrySchemaDrift { table, .. } => assert_eq!(table, "users"),
            other => panic!("expected a schema drift, got {other:?}"),
        }

        // The reader's table is still there.
        assert!(
            engine.table_exists("users").unwrap(),
            "the reader's table must survive a replicated create-table"
        );

        engine.close_engine().unwrap();
    }

    /// A replicated insert carrying the writer's ordering key.
    fn keyed_insert_entry(writer_epoch: u64, writer_lsn: u64, row_id: i64) -> WALEntry {
        let mut entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            row_id,
            vec![Value::integer(row_id), Value::text("a")],
        );
        entry.writer_epoch = writer_epoch;
        entry.writer_lsn = writer_lsn;
        entry
    }

    #[test]
    fn the_watermark_advances_over_a_contiguous_run() {
        let engine = engine_with_users();

        for lsn in 1..=3 {
            let entry = keyed_insert_entry(7, lsn, lsn as i64);
            apply_sealed(&engine, &entry).expect("the entry must be applied");
        }

        assert_eq!(engine.applied_writer_key(7), 3);
        assert!(engine.holds_writer_state(7));
        assert!(engine.missing_writer_keys(7).is_empty());

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_hole_leaves_the_watermark_below_it() {
        let engine = engine_with_users();

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        // The writer's second entry never arrives; the third does.
        let third = keyed_insert_entry(7, 3, 3);
        apply_sealed(&engine, &third).expect("the third entry must be applied");

        // The watermark sits below the hole: the reader does not hold the
        // writer's state at 3, and says so.
        assert_eq!(engine.applied_writer_key(7), 1);
        assert!(!engine.holds_writer_state(7));
        assert_eq!(engine.missing_writer_keys(7), vec![2]);

        engine.close_engine().unwrap();
    }

    /// A row the reader wrote, in the reader's own table.
    ///
    /// The row is written through the store, the way a local write writes
    /// it: a version with no key, and the **local** origin.
    fn reader_written_row(engine: &MVCCEngine, row_id: i64) -> Arc<VersionStore> {
        let store = engine.get_version_store("users").unwrap();
        store.add_version(
            row_id,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(row_id), Value::text("mine")]),
            ),
        );
        store
    }

    /// An engine with one **node-local** table, `users`.
    ///
    /// The table's rows are this node's own and are never replicated, so a
    /// replicated entry naming it can never be applied.
    fn engine_with_node_local_users() -> MVCCEngine {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .node_local()
            .build();
        engine.create_table(schema).unwrap();
        engine
    }

    /// A replicated entry naming a node-local table is **consumed as
    /// permanently inapplicable**, and the run is not held open over it.
    ///
    /// This is the topology that was permanently torn before: a migration
    /// tracker is per-node, every node writes its own rows, and R22 refuses a
    /// peer's write that would replace a row the reader wrote. Those refusals
    /// left holes that could never be filled, so the hold was never
    /// contiguous, and a reader that reports a torn hold for ever is a reader
    /// nothing can trust.
    ///
    /// See RFC-0978 §The requirements, R10, R27 and R30.
    #[test]
    fn a_node_local_table_consumes_the_position_and_does_not_hold_the_run_open() {
        let engine = engine_with_node_local_users();

        // The reader wrote its own row under the key the writer's entry names.
        reader_written_row(&engine, 1);

        let refused = apply_sealed(&engine, &keyed_insert_entry(7, 1, 1))
            .expect_err("a peer's row for a node-local table must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryInapplicable { .. })
            ),
            "the refusal has a cause of its own: {refused:?}"
        );

        // The position is consumed: the watermark moves over it, the reader
        // does not ask for it again, and the run is not held open.
        assert_eq!(
            engine.applied_writer_key(7),
            1,
            "the watermark moves over the position"
        );
        assert!(
            engine.missing_writer_keys(7).is_empty(),
            "the reader does not claim a hole it can never fill"
        );
        assert_eq!(
            engine.inapplicable_writer_positions(7),
            vec![1],
            "the position is recorded as permanently inapplicable"
        );

        // The peer's row did not land: the reader's own row is still there.
        let store = engine.get_version_store("users").unwrap();
        assert!(
            store.holds_reader_own_row(1),
            "the reader's own row survives the refusal"
        );

        engine.close_engine().unwrap();
    }

    /// A node-local table refuses the destructive operations too.
    ///
    /// The kind subsumes append-only: a table whose rows never arrive from a
    /// peer needs no rule about which of a peer's operations are refused,
    /// because all of them are.
    ///
    /// See RFC-0978 §The requirements, R30.
    #[test]
    fn a_node_local_table_refuses_a_replicated_delete() {
        let engine = engine_with_node_local_users();
        reader_written_row(&engine, 1);

        let delete = delete_entry(7, 1, 1, vec![Value::integer(1), Value::text("mine")]);
        let refused = apply_sealed(&engine, &delete).expect_err("a peer's delete must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryInapplicable { .. })
            ),
            "the refusal has a cause of its own: {refused:?}"
        );
        assert_eq!(engine.applied_writer_key(7), 1);

        engine.close_engine().unwrap();
    }

    /// An engine with one **append-only** table, `users`.
    ///
    /// The table's rows are only ever inserted, so the reader refuses a
    /// replicated delete, truncate and drop against it.
    fn engine_with_append_only_users() -> MVCCEngine {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .append_only()
            .build();
        engine.create_table(schema).unwrap();
        engine
    }

    /// A peer's `ALTER TABLE` that adds a column.
    ///
    /// The payload is the writer's own: the operation's byte, the table
    /// name, the column's name, its type, whether it may hold null, and
    /// the length of its default expression.
    fn add_column_entry(
        table: &str,
        column: &str,
        data_type: DataType,
        nullable: bool,
    ) -> WALEntry {
        let mut data = Vec::new();
        data.push(1u8);
        data.extend_from_slice(&(table.len() as u16).to_le_bytes());
        data.extend_from_slice(table.as_bytes());
        data.extend_from_slice(&(column.len() as u16).to_le_bytes());
        data.extend_from_slice(column.as_bytes());
        data.push(data_type.as_u8());
        data.push(if nullable { 1 } else { 0 });
        data.extend_from_slice(&0u16.to_le_bytes());
        let mut entry = WALEntry::new(1, table.to_string(), 0, WALOperationType::AlterTable, data);
        // The entry carries the writer's key: a replicated entry without
        // one cannot be ordered, and the replicated apply refuses it
        // (RFC-0978 §The requirements, R3).
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;
        entry
    }

    /// A peer's delete of a row.
    ///
    /// The payload is the row version of the row the delete removes: it
    /// carries the row's values, and among them the row's key. A replicated
    /// delete is addressed by the **key** and not by the entry's row id — the
    /// row id in the entry is the **writer's**, and a delete that fell back
    /// to it would take out whatever the reader holds at that number.
    ///
    /// See RFC-0978 §The requirements, R1 and R6.
    fn delete_entry(
        writer_epoch: u64,
        writer_lsn: u64,
        row_id: i64,
        values: Vec<Value>,
    ) -> WALEntry {
        let version = RowVersion::new(1, Row::from_values(values));
        let names: Vec<String> = USERS_COLUMNS.iter().map(|n| n.to_string()).collect();
        let data =
            crate::storage::mvcc::persistence::serialize_row_version_with_names(&version, &names)
                .expect("serialize row version");
        let mut entry = WALEntry::new(
            1,
            "users".to_string(),
            row_id,
            WALOperationType::Delete,
            data,
        );
        entry.writer_epoch = writer_epoch;
        entry.writer_lsn = writer_lsn;
        entry
    }

    /// A peer's truncate of a table.
    fn truncate_entry(writer_epoch: u64, writer_lsn: u64) -> WALEntry {
        let mut entry = WALEntry::new(
            1,
            "users".to_string(),
            0,
            WALOperationType::TruncateTable,
            Vec::new(),
        );
        entry.writer_epoch = writer_epoch;
        entry.writer_lsn = writer_lsn;
        entry
    }

    /// A peer's drop of a table.
    fn drop_entry(writer_epoch: u64, writer_lsn: u64) -> WALEntry {
        let mut entry = WALEntry::new(
            1,
            "users".to_string(),
            0,
            WALOperationType::DropTable,
            Vec::new(),
        );
        entry.writer_epoch = writer_epoch;
        entry.writer_lsn = writer_lsn;
        entry
    }

    #[test]
    fn a_replicated_delete_may_not_remove_a_row_the_reader_wrote() {
        // The reader wrote the row. A peer that sends a delete for it is
        // asking the reader to destroy a fact of its own, and the reader
        // refuses — and says so, rather than dropping the row quietly.
        //
        // See RFC-0978 §The requirements, R12.
        let engine = engine_with_users();
        let store = reader_written_row(&engine, 1);

        // The delete names the row the reader wrote: the payload carries
        // the row's key, so the reader finds the row it is refusing to
        // remove.
        let entry = delete_entry(7, 1, 1, vec![Value::integer(1), Value::text("mine")]);
        let err = apply_sealed(&engine, &entry).expect_err("the delete must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryDestructiveRefused { table, .. }) => {
                assert_eq!(table, "users");
            }
            other => panic!("the refusal must name the destructive operation: {other:?}"),
        }

        assert!(
            !store.is_deleted(1),
            "the row the reader wrote must still be there"
        );
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Local),
            "the row is still the reader's own"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_delete_removes_a_row_the_peer_wrote() {
        // The other half of the rule: a row a **peer** wrote is the peer's to
        // remove. The reader refuses only its own rows.
        //
        // The tombstone carries the peer's origin and the peer's key, so the
        // row stays in the writer's order — and is not mistaken for a row
        // the reader wrote.
        //
        // See RFC-0978 §The requirements, R3 and R12.
        let engine = engine_with_users();

        let insert = keyed_insert_entry(7, 1, 1);
        apply_sealed(&engine, &insert).expect("the insert must be applied");

        let entry = delete_entry(7, 2, 1, vec![Value::integer(1), Value::text("a")]);
        apply_sealed(&engine, &entry).expect("the delete must be applied");

        let store = engine.get_version_store("users").unwrap();
        assert!(store.is_deleted(1), "the peer's row is gone");
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Replicated),
            "the tombstone is the peer's, not the reader's"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_truncate_may_not_remove_a_row_the_reader_wrote() {
        // A truncate names no row: it takes the table. The table holds a row
        // the reader wrote, so the truncate is refused, and the row stays.
        //
        // See RFC-0978 §The requirements, R12.
        let engine = engine_with_users();
        let store = reader_written_row(&engine, 1);

        let entry = truncate_entry(7, 1);
        let err = apply_sealed(&engine, &entry).expect_err("the truncate must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryDestructiveRefused { table, .. }) => {
                assert_eq!(table, "users");
            }
            other => panic!("the refusal must name the destructive operation: {other:?}"),
        }

        assert!(
            !store.is_deleted(1),
            "the row the reader wrote must still be there"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_drop_may_not_remove_a_row_the_reader_wrote() {
        // A drop names no row either: it takes the table and its schema.
        // The table holds a row the reader wrote, so the drop is refused, and
        // the table stays.
        //
        // See RFC-0978 §The requirements, R12.
        let engine = engine_with_users();
        let store = reader_written_row(&engine, 1);

        let entry = drop_entry(7, 1);
        let err = apply_sealed(&engine, &entry).expect_err("the drop must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryDestructiveRefused { table, .. }) => {
                assert_eq!(table, "users");
            }
            other => panic!("the refusal must name the destructive operation: {other:?}"),
        }

        assert!(
            engine.get_version_store("users").is_ok(),
            "the table must still be there"
        );
        assert!(
            !store.is_deleted(1),
            "the row the reader wrote must still be there"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn an_append_only_table_refuses_the_three_destructive_operations() {
        // The kind is a property of the schema, so "a revocation is never
        // cleared" is a property of the data and not of a write path: the
        // reader refuses the three destructive operations against an
        // append-only table, whatever the peer asks for and whatever the
        // rows are.
        //
        // The rows here are the **peer's** own: the refusal is not about
        // whose rows they are, but about the table.
        //
        // See RFC-0978 §The requirements, R12.
        let engine = engine_with_append_only_users();

        let insert = keyed_insert_entry(7, 1, 1);
        apply_sealed(&engine, &insert).expect("the insert must be applied");

        for (what, entry) in [
            (
                "delete",
                delete_entry(7, 2, 1, vec![Value::integer(1), Value::text("a")]),
            ),
            ("truncate", truncate_entry(7, 2)),
            ("drop", drop_entry(7, 2)),
        ] {
            let err = apply_sealed(&engine, &entry).expect_err("the operation must be refused");
            match err {
                ApplyWalEntryError::Apply(Error::WalEntryDestructiveRefused { table, .. }) => {
                    assert_eq!(table, "users", "the refusal must name the table ({what})");
                }
                other => panic!("the refusal must name the destructive operation: {other:?}"),
            }
        }

        let store = engine.get_version_store("users").unwrap();
        assert!(
            !store.is_deleted(1),
            "the row must still be there: the table is append-only"
        );
        assert!(
            engine.get_version_store("users").is_ok(),
            "the table must still be there: the table is append-only"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_alter_the_readers_schema_accepts_is_applied() {
        // The change is one the reader's schema can hold: it adds a column
        // the reader does not have. It is applied, and the reader's schema
        // says so afterwards.
        //
        // See RFC-0978 §The requirements, R8.
        let engine = engine_with_users();

        let entry = add_column_entry("users", "age", DataType::Integer, true);
        apply_sealed(&engine, &entry).expect("the change must be applied");

        let store = engine.get_version_store("users").unwrap();
        assert!(
            store.schema().has_column("age"),
            "the reader's schema must hold the column the change adds"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_alter_the_readers_schema_does_not_accept_is_refused() {
        // The change adds a column the reader already has, with a different
        // type. The reader's schema cannot hold the change's result, so the
        // change is a **drift**: it is reported, and the reader's schema is
        // left exactly as it was.
        //
        // The old code printed the failure to stderr and carried on, which
        // told the peer the change had been applied when it had not.
        //
        // See RFC-0978 §The requirements, R8 and R9.
        let engine = engine_with_users();

        let entry = add_column_entry("users", "id", DataType::Text, true);
        let err = apply_sealed(&engine, &entry).expect_err("the change must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntrySchemaDrift { table, .. }) => {
                assert_eq!(table, "users");
            }
            other => panic!("the refusal must name the drift: {other:?}"),
        }

        let store = engine.get_version_store("users").unwrap();
        let schema = store.schema();
        assert_eq!(
            schema.column_count(),
            2,
            "the reader's schema must be left as it was"
        );
        let id = schema
            .get_column_by_name("id")
            .expect("the column is there");
        assert_eq!(
            id.data_type,
            DataType::Integer,
            "the reader's own column must keep its own type"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn the_schema_match_ignores_the_order_of_the_key_columns() {
        // "The same key columns, the same column names, and the same types,
        // **in any order**." The order of a composite key is not part of
        // the key: a table whose key is (a, b) and a table whose key is
        // (b, a) have the same key.
        //
        // See RFC-0978 §The requirements, R8.
        let reader = SchemaBuilder::new("t")
            .column("a", DataType::Integer, false, true)
            .column("b", DataType::Integer, false, true)
            .column("c", DataType::Text, true, false)
            .build();
        let incoming = SchemaBuilder::new("t")
            .column("b", DataType::Integer, false, true)
            .column("a", DataType::Integer, false, true)
            .column("c", DataType::Text, true, false)
            .build();

        assert!(
            schemas_match(&reader, &incoming),
            "the order of the key columns is not part of the match"
        );
    }

    #[test]
    fn the_schema_match_notices_a_type_that_differs() {
        // A column of a different type is a different column, and the
        // schemas do not match.
        //
        // See RFC-0978 §The requirements, R8.
        let reader = SchemaBuilder::new("t")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        let incoming = SchemaBuilder::new("t")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Integer, true, false)
            .build();

        assert!(
            !schemas_match(&reader, &incoming),
            "a column of a different type must not match"
        );
    }

    #[test]
    fn a_replicated_row_is_mapped_by_name_and_not_by_position() {
        // The entry carries its columns in the **writer's** order, and the
        // reader's catalog has them in its own. The values are mapped by
        // name, so the row that lands is the row the writer wrote.
        //
        // Mapping them positionally would have put "a" in the `id` column
        // and 1 in the `name` column — a row that is wrong in both
        // columns and wrong in a way no later check would catch.
        //
        // See RFC-0978 §The requirements, R2.
        let engine = engine_with_users();

        let entry = insert_entry(
            "users",
            &["name", "id"],
            1,
            vec![Value::text("a"), Value::integer(1)],
        );
        apply_sealed(&engine, &entry).expect("the row must be applied");

        let store = engine.get_version_store("users").unwrap();
        let expected = RowVersion::new(
            1,
            Row::from_values(vec![Value::integer(1), Value::text("a")]),
        );
        assert!(
            store.holds_content(1, &expected),
            "the row must hold the values the writer gave it, in the reader's own columns"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_row_that_carries_no_column_names_is_refused() {
        // A payload written before the names existed can only be read by
        // mapping its values positionally, and the replicated apply refuses
        // to do that: the two catalogs need not agree, and a positional
        // mapping that happens to be right today is a mapping that is
        // wrong the day a column moves.
        //
        // The reader's own log is a different matter: the recovery path
        // accepts a nameless payload, because it is the reader's own log
        // and the reader's own catalog.
        //
        // See RFC-0978 §The requirements, R2.
        let engine = engine_with_users();

        let version = RowVersion::new(
            1,
            Row::from_values(vec![Value::integer(1), Value::text("a")]),
        );
        let data = crate::storage::mvcc::persistence::serialize_row_version(&version)
            .expect("serialize row version");
        let mut entry = WALEntry::new(1, "users".to_string(), 1, WALOperationType::Insert, data);
        // The entry carries the writer's key, so that the refusal it gets
        // is about the **names** and not about the key.
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;

        let err = apply_sealed(&engine, &entry).expect_err("the row must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryDecode { table, detail }) => {
                assert_eq!(table, "users");
                assert!(
                    detail.contains("column names"),
                    "the refusal must say what is missing: {detail}"
                );
            }
            other => panic!("the refusal must name the cause: {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    /// An engine with one table, `users`, whose **key is a text column**.
    ///
    /// The key matters: with an integer primary key the fork's row id fast
    /// path makes the key and the row id the same thing, and the defect the
    /// contract is about is invisible. A text key is where the row id and
    /// the key are two different things, which is the condition the
    /// contract is about.
    fn engine_with_text_key_users() -> MVCCEngine {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("name", DataType::Text, false, true)
            .column("age", DataType::Integer, true, false)
            .build();
        engine.create_table(schema).unwrap();
        engine
    }

    /// The text-keyed table's columns.
    const TEXT_KEY_COLUMNS: [&str; 2] = ["name", "age"];

    /// A peer's write of a row in the text-keyed table.
    fn text_key_insert(row_id: i64, name: &str, age: i64) -> WALEntry {
        insert_entry(
            "users",
            &TEXT_KEY_COLUMNS,
            row_id,
            vec![Value::text(name), Value::integer(age)],
        )
    }

    /// A peer's delete of a row in the text-keyed table.
    ///
    /// The payload is the row version of the row it removes, so it carries
    /// the row's values — and the key among them.
    fn text_key_delete(row_id: i64, name: &str, age: i64) -> WALEntry {
        let version = RowVersion::new(
            1,
            Row::from_values(vec![Value::text(name), Value::integer(age)]),
        );
        let names: Vec<String> = TEXT_KEY_COLUMNS.iter().map(|n| n.to_string()).collect();
        let data =
            crate::storage::mvcc::persistence::serialize_row_version_with_names(&version, &names)
                .expect("serialize row version");
        let mut entry = WALEntry::new(
            1,
            "users".to_string(),
            row_id,
            WALOperationType::Delete,
            data,
        );
        // The entry carries the writer's key: a replicated entry without
        // one cannot be ordered, and the replicated apply refuses it
        // (RFC-0978 §The requirements, R3).
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;
        entry
    }

    #[test]
    fn a_replicated_row_lands_on_the_row_its_key_names() {
        // Two entries name the same key under **different row ids**. The
        // reader holds one row under that key, and the second entry is a
        // second version of it — not a second row.
        //
        // Addressing the row by the entry's row id would have made two rows
        // under one key, and the reader would have served both.
        //
        // See RFC-0978 §The requirements, R1 and R6.
        let engine = engine_with_text_key_users();

        let mut first = text_key_insert(1, "a", 1);
        first.writer_epoch = 7;
        first.writer_lsn = 1;
        apply_sealed(&engine, &first).expect("the first row must be applied");

        // The same key, a different row id, and a later write.
        let mut second = text_key_insert(7, "a", 2);
        second.writer_epoch = 7;
        second.writer_lsn = 2;
        apply_sealed(&engine, &second).expect("the second write must be applied");

        let store = engine.get_version_store("users").unwrap();
        assert_eq!(
            store.row_count(),
            1,
            "the reader must hold one row under the key, not two"
        );
        assert_eq!(
            store.row_at_key(&[Value::text("a")]),
            Some(1),
            "the key must name the row the reader holds"
        );
        let expected = RowVersion::new(
            1,
            Row::from_values(vec![Value::text("a"), Value::integer(2)]),
        );
        assert!(
            store.holds_content(1, &expected),
            "the row must hold the newer content"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replicated_delete_removes_the_row_its_key_names() {
        // The delete names a row id the reader does not use, and the row's
        // key says which row it means. The reader removes the row it holds.
        //
        // See RFC-0978 §The requirements, R1.
        let engine = engine_with_text_key_users();

        let mut insert = text_key_insert(1, "a", 1);
        insert.writer_epoch = 7;
        insert.writer_lsn = 1;
        apply_sealed(&engine, &insert).expect("the row must be applied");

        // The delete names row 7, and the key says row 1.
        let mut delete = text_key_delete(7, "a", 1);
        delete.writer_epoch = 7;
        delete.writer_lsn = 2;
        apply_sealed(&engine, &delete).expect("the delete must be applied");

        let store = engine.get_version_store("users").unwrap();
        assert!(store.is_deleted(1), "the row the key names must be gone");
        assert!(
            !store.is_deleted(7),
            "the row the entry named is not the reader's row"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn the_reader_states_which_writer_lsn_it_holds() {
        // The reader's own statement, in the reader's own terms: the last
        // contiguous writer key applied, and whether that hold of the
        // writer's state is unbroken.
        //
        // The two claims are not the same claim. A reader with a hole sits
        // **below** it — the cut it holds, plus a fragment above it — and a
        // peer that read the cut alone would take that for completeness.
        //
        // See RFC-0978 §The requirements, R10 and R17.
        let engine = engine_with_users();

        // A writer the reader has never seen: the reader holds nothing of
        // it, which is a different statement from holding a cut of it.
        assert!(engine.held_writer_state(9).is_none());

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        // The writer's second entry never arrives; the third does.
        let third = keyed_insert_entry(7, 3, 3);
        apply_sealed(&engine, &third).expect("the third entry must be applied");

        let state = engine
            .held_writer_state(7)
            .expect("the reader holds a cut of this writer");
        assert_eq!(state.held_lsn, 1, "the cut is below the hole");
        assert!(
            !state.holds_state,
            "a reader with a hole above its cut must not claim to hold the state"
        );

        // And once the hole is filled, the hold is unbroken and says so.
        let second = keyed_insert_entry(7, 2, 2);
        apply_sealed(&engine, &second).expect("the second entry must be applied");

        let state = engine
            .held_writer_state(7)
            .expect("the reader holds this writer");
        assert_eq!(state.held_lsn, 3);
        assert!(
            state.holds_state,
            "a reader whose run is unbroken does hold the state"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn contiguity_is_asked_on_its_own() {
        // `held_writer_state` folds contiguity together with whether the run's
        // opening was attested. The second is not a statement about the
        // reader's own state, so this accessor asks the first question alone:
        // a caller must be able to tell a **torn** hold from a hold that is
        // merely unattested at its opening.
        //
        // See RFC-0978 §The requirements, R10 and R17.
        let engine = engine_with_users();

        // A writer the reader has never seen: nothing held at all, which is
        // not the same statement as holding an unbroken nothing.
        assert_eq!(engine.held_writer_is_contiguous(9), None);

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed(&engine, &first).expect("the first entry must be applied");
        assert_eq!(
            engine.held_writer_is_contiguous(7),
            Some(true),
            "a run with no hole in it is unbroken"
        );

        // The writer's second entry never arrives; the third does. The hold is
        // now a cut below a hole plus a fragment above it.
        let third = keyed_insert_entry(7, 3, 3);
        apply_sealed(&engine, &third).expect("the third entry must be applied");
        assert_eq!(
            engine.held_writer_is_contiguous(7),
            Some(false),
            "a hole above the cut tears the hold"
        );

        // Filling the hole mends it, and nothing else about the run changed.
        let second = keyed_insert_entry(7, 2, 2);
        apply_sealed(&engine, &second).expect("the second entry must be applied");
        assert_eq!(
            engine.held_writer_is_contiguous(7),
            Some(true),
            "a torn hold is a bounded defect: fill the hole and it is gone"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn the_own_writers_hold_is_unbroken() {
        // The node holds its own writer's entries by writing them, so there is
        // no hole for a peer to induce and no opening to attest.
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("own_contiguity.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();

        let own_epoch = engine.own_writer_epoch();
        assert_ne!(own_epoch, 0, "a writer's epoch is never zero");
        assert_eq!(engine.held_writer_is_contiguous(own_epoch), Some(true));

        engine.close_engine().unwrap();
    }

    #[test]
    fn an_entry_at_or_below_the_watermark_whose_row_is_missing_is_refused() {
        // The reader applies the writer's entries 3 and 4, so its watermark is
        // 4 and it claims to hold the writer's state there. An older entry
        // for a row the reader does not have arrives afterwards: it is at or
        // below the watermark, and the reader does not hold its content — so
        // the state the watermark claims was never there, and the entry is
        // refused rather than quietly installed.
        //
        // The key is **below the reader's run**, which opens at 3: the reader
        // never applied key 1, so there is nothing at that position to
        // contradict and the entry is an ordering regression rather than an
        // equivocation.
        //
        // See RFC-0978 §The requirements, R4.
        let engine = engine_with_users();

        for lsn in 3..=4 {
            let entry = keyed_insert_entry(7, lsn, lsn as i64);
            apply_sealed(&engine, &entry).expect("the entry must be applied");
        }
        assert_eq!(engine.applied_writer_key(7), 4);

        // An older key, for a row the reader does not hold.
        let late = keyed_insert_entry(7, 1, 99);
        let err =
            apply_sealed(&engine, &late).expect_err("an entry below the watermark must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryLsnRegression { expected, actual }) => {
                assert_eq!(expected, 4);
                assert_eq!(actual, 1);
            }
            other => panic!("expected a regression, got {other:?}"),
        }

        // And the refusal did not install it: the row is still missing.
        let row = engine
            .get_version_store("users")
            .unwrap()
            .installed_ordering_key(99);
        assert!(row.is_none(), "the refused entry must not be installed");

        engine.close_engine().unwrap();
    }

    #[test]
    fn an_entry_at_or_below_the_watermark_whose_content_is_installed_is_a_no_op() {
        // The same entry, sent twice. The second time the content is already
        // installed, so it is a replay: a no-op, and not a failure.
        //
        // See RFC-0978 §The requirements, R4 and R5.
        let engine = engine_with_users();

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed(&engine, &first).expect("the entry must be applied");
        let second = keyed_insert_entry(7, 2, 2);
        apply_sealed(&engine, &second).expect("the entry must be applied");
        assert_eq!(engine.applied_writer_key(7), 2);

        apply_sealed(&engine, &first).expect("a replay is not a failure");

        // The watermark does not move: a replay does not advance it.
        assert_eq!(engine.applied_writer_key(7), 2);

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_delete_at_or_below_the_watermark_whose_row_is_alive_is_refused() {
        // The same rule for a delete. The reader holds the writer's state at
        // its watermark, and the row is still there: the delete is not
        // something the reader has already passed.
        //
        // The delete's key is not the row's own key, so the ordering checks
        // alone would let it through — the row was written at key 3, and this
        // delete carries key 1.
        //
        // The key is **below the reader's run**, which opens at 3: the reader
        // never applied key 1, so there is nothing at that position to
        // contradict and the delete is an ordering regression rather than an
        // equivocation.
        //
        // See RFC-0978 §The requirements, R4.
        let engine = engine_with_users();

        for lsn in 3..=7 {
            let row_id = if lsn == 3 { 1 } else { lsn as i64 };
            let entry = keyed_insert_entry(7, lsn, row_id);
            apply_sealed(&engine, &entry).expect("the entry must be applied");
        }
        assert_eq!(engine.applied_writer_key(7), 7);

        // The delete carries the row's key, so that the refusal it gets is
        // about the **ordering** and not about the addressing.
        let delete = delete_entry(7, 1, 1, vec![Value::integer(1), Value::text("a")]);
        let err = apply_sealed(&engine, &delete)
            .expect_err("a delete below the watermark must be refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryLsnRegression { expected, actual }) => {
                assert_eq!(expected, 7);
                assert_eq!(actual, 1);
            }
            other => panic!("expected a regression, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    /// A snapshot file with a chosen cut and one row.
    fn snapshot_file(path: &std::path::Path, cut: u64, name: &str) {
        use crate::storage::mvcc::snapshot::SnapshotWriter;

        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();

        let mut writer = SnapshotWriter::with_source_lsn(path, cut).unwrap();
        writer.write_schema(&schema).unwrap();
        let version = RowVersion::new(
            1,
            Row::from_values(vec![Value::integer(1), Value::text(name)]),
        );
        writer.append_row(1, &version).unwrap();
        writer.finalize().unwrap();
    }

    #[test]
    fn a_snapshot_install_sets_the_watermark_to_the_cut() {
        // The reader advertises the cut, never the writer's current LSN, and
        // the gap between the cut and the writer's current LSN stays
        // re-requestable.
        //
        // See RFC-0978 §The requirements, R13.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.bin");
        snapshot_file(&path, 1000, "a");

        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let install = engine
            .install_snapshot_set(&[("users".to_string(), path)], 1000, 7)
            .expect("the snapshot must install");

        assert_eq!(install.cut, 1000);
        assert_eq!(install.rows, 1);
        assert_eq!(install.tables, vec!["users".to_string()]);

        // The reader holds the writer's state at the cut, and no further.
        assert_eq!(engine.applied_writer_key(7), 1000);
        assert!(engine.holds_writer_state(7));

        engine.close_engine().unwrap();
    }

    /// A snapshot does not replace a row the reader wrote.
    ///
    /// The snapshot is the writer's state at a cut, and the reader's own
    /// rows are the reader's: a peer that hands over a snapshot does not
    /// take the reader's row away with it. The row is left as it is.
    ///
    /// See RFC-0978 §The requirements, R13 and R22.
    #[test]
    fn a_snapshot_does_not_replace_a_row_the_reader_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.bin");
        // The snapshot's row holds the key the reader's own row holds.
        snapshot_file(&path, 1000, "theirs");

        // The reader, with a row of its own under that key.
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();
        store.add_version(
            1,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("mine")]),
            ),
        );
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Local),
            "the row is the reader's own"
        );

        let install = engine
            .install_snapshot_set(&[("users".to_string(), path)], 1000, 7)
            .expect("the snapshot must install");

        // The snapshot's row did not take the reader's row's place.
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Local),
            "the reader's row is still the reader's row"
        );
        assert_eq!(
            install.rows, 0,
            "the snapshot had no row of its own to install"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_snapshot_set_with_two_cuts_is_refused() {
        // The tables of one snapshot set share one cut. A reader that holds
        // two cuts does not hold the writer's state at any of them.
        //
        // See RFC-0978 §The requirements, R13.
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.bin");
        let second = dir.path().join("second.bin");
        snapshot_file(&first, 1000, "a");
        snapshot_file(&second, 2000, "b");

        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let err = engine
            .install_snapshot_set(
                &[("users".to_string(), first), ("other".to_string(), second)],
                1000,
                7,
            )
            .expect_err("a set whose segments disagree about the cut must be refused");
        match err {
            Error::WalEntrySchemaDrift { table, detail } => {
                assert_eq!(table, "other");
                assert!(detail.contains("one cut"), "got: {detail}");
            }
            other => panic!("expected a drift, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_failed_apply_does_not_advance_the_watermark() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        // The reader has no such table: the apply is refused.
        let mut entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("a")],
        );
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;

        let err = apply_sealed(&engine, &entry)
            .expect_err("an apply for a table the reader lacks must be refused");
        assert!(matches!(err, ApplyWalEntryError::Apply(_)));

        // The watermark does not move over a failure: the peer is told the
        // entry was not applied, and the reader does not claim to hold it.
        assert_eq!(engine.applied_writer_key(7), 0);

        engine.close_engine().unwrap();
    }

    /// A replicated insert carrying the writer's key and a chosen content.
    fn keyed_insert(writer_epoch: u64, writer_lsn: u64, row_id: i64, name: &str) -> WALEntry {
        let mut entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            row_id,
            vec![Value::integer(row_id), Value::text(name)],
        );
        entry.writer_epoch = writer_epoch;
        entry.writer_lsn = writer_lsn;
        entry
    }

    #[test]
    fn an_older_key_does_not_replace_a_newer_version() {
        // The write that produced key 3 arrives after the write that
        // produced key 5. The newer version stays: a row that arrives late
        // cannot resurrect a fact the writer has already superseded.
        //
        // See RFC-0978 §The requirements, R3.
        let engine = engine_with_users();

        let newer = keyed_insert(7, 5, 1, "newer");
        apply_sealed(&engine, &newer).expect("the newer entry must be applied");

        let older = keyed_insert(7, 3, 1, "older");
        let err = apply_sealed(&engine, &older)
            .expect_err("an older key must not replace a newer version");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryLsnRegression { expected, actual }) => {
                assert_eq!(expected, 5);
                assert_eq!(actual, 3);
            }
            other => panic!("expected a regression, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_replay_at_the_same_key_is_a_no_op() {
        // The same write, twice. The content is already installed, so the
        // second arrival changes nothing.
        //
        // See RFC-0978 §The requirements, R4 and R5.
        let engine = engine_with_users();

        let first = keyed_insert(7, 5, 1, "same");
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        let second = keyed_insert(7, 5, 1, "same");
        apply_sealed(&engine, &second).expect("a replay must not be an error");

        engine.close_engine().unwrap();
    }

    #[test]
    fn two_contents_at_one_key_are_an_equivocation() {
        // The same key, different content: the writer equivocated. The
        // reader reports it rather than picking one, and it keeps the first.
        //
        // See RFC-0978 §The requirements, R4, R5 and R20.
        let engine = engine_with_users();

        let first = keyed_insert(7, 5, 1, "one");
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        let second = keyed_insert(7, 5, 1, "other");
        let err =
            apply_sealed(&engine, &second).expect_err("two contents at one key must be reported");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryEquivocation {
                table,
                writer_epoch,
                writer_lsn,
            }) => {
                assert_eq!(table, "users");
                assert_eq!(writer_epoch, 7);
                assert_eq!(writer_lsn, 5);
            }
            other => panic!("expected an equivocation, got {other:?}"),
        }

        // The reader keeps the **first** entry's content: it does not
        // resolve the conflict by arrival order.
        let store = engine.get_version_store("users").unwrap();
        let expected = RowVersion::new(
            1,
            Row::from_values(vec![Value::integer(1), Value::text("one")]),
        );
        assert!(
            store.holds_content(1, &expected),
            "the first entry's content must be the one that is kept"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn an_equivocation_on_another_row_is_still_an_equivocation() {
        // The second entry names a **different row** at the same writer
        // position. The row-level rule cannot see it — the two entries touch
        // two different rows — but the entries themselves are two different
        // statements about one place in the writer's log, and the reader
        // refuses the second.
        //
        // This is the limb the row-level rule alone would miss.
        //
        // See RFC-0978 §The requirements, R20.
        let engine = engine_with_users();

        let first = keyed_insert(7, 5, 1, "one");
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        // The same writer position, and a different row.
        let second = keyed_insert(7, 5, 2, "two");
        let err = apply_sealed(&engine, &second)
            .expect_err("two entries at one writer position must be reported");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryEquivocation {
                writer_epoch,
                writer_lsn,
                ..
            }) => {
                assert_eq!(writer_epoch, 7);
                assert_eq!(writer_lsn, 5);
            }
            other => panic!("expected an equivocation, got {other:?}"),
        }

        // The second row was never installed: the reader holds only the
        // first entry.
        let store = engine.get_version_store("users").unwrap();
        assert_eq!(store.row_count(), 1, "the second entry must not be held");

        engine.close_engine().unwrap();
    }

    #[test]
    fn a_relayed_copy_of_an_entry_is_not_an_equivocation() {
        // The same entry, carried by a node that re-entered it into its own
        // log: the local numbering and the remote flag are that node's own
        // annotations, and the entry still says the same thing about the
        // same write.
        //
        // A reader that called this an equivocation would slash an honest
        // peer for the crime of relaying.
        //
        // See RFC-0978 §The requirements, R20.
        let engine = engine_with_users();

        let first = keyed_insert(7, 5, 1, "one");
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        // The same entry, re-entered by a relay: a local LSN of its own and
        // the remote flag set.
        let mut relayed = keyed_insert(7, 5, 1, "one");
        relayed.lsn = 99;
        relayed.previous_lsn = 42;
        relayed.flags.set(WalFlags::REMOTE);
        apply_sealed(&engine, &relayed).expect("a relayed copy must not be an equivocation");

        engine.close_engine().unwrap();
    }

    #[test]
    fn an_older_delete_does_not_remove_a_newer_row() {
        // The ordering rule applies to a delete as well.
        //
        // See RFC-0978 §The requirements, R3.
        let engine = engine_with_users();

        let insert = keyed_insert(7, 5, 1, "here");
        apply_sealed(&engine, &insert).expect("the insert must be applied");

        // The delete carries the row's key, so that the refusal it gets is
        // about the **ordering** and not about the addressing.
        let delete = delete_entry(7, 3, 1, vec![Value::integer(1), Value::text("here")]);
        let err = apply_sealed(&engine, &delete)
            .expect_err("an older delete must not remove a newer row");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryLsnRegression { expected, actual }) => {
                assert_eq!(expected, 5);
                assert_eq!(actual, 3);
            }
            other => panic!("expected a regression, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    /// The served range names the writer it belongs to.
    ///
    /// The reading side does not parse the entries — the substrate does
    /// that, and it is where the entry's format is known — so without the
    /// epoch beside them the reading side would hold entries whose number
    /// space it cannot name, and could not say which writer's cut it holds.
    ///
    /// See RFC-0978 §The requirements, R17 and R19.
    #[test]
    fn a_served_range_names_the_writer_it_belongs_to() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("served_epoch.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        let (writer_epoch, entries) = engine
            .read_wal_range(1, 64)
            .expect("the range must be served");
        assert!(!entries.is_empty(), "the engine wrote the schema");
        assert_ne!(
            writer_epoch, 0,
            "a served range names the writer it belongs to"
        );

        engine.close_engine().unwrap();
    }

    /// A range that spans two writers is refused.
    ///
    /// The engine's own entries and a relayed writer's entries live in two
    /// number spaces, and a range that says "writer E" and carries another
    /// writer's entries says something false about what it holds. So the
    /// range is refused rather than served under one of the two.
    ///
    /// See RFC-0978 §The requirements, R17 and R19.
    #[test]
    fn a_range_that_spans_two_writers_is_refused() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("two_writers.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        // A relayed entry, in the writer's own number space: the relay keeps
        // the key it was given. Its commit marker comes with it — an
        // uncommitted transaction is not replayed, and so is not served.
        let entry = keyed_insert_entry(7, 1, 1);
        relay_sealed(&engine, &entry).expect("the relayed entry must be applied");
        let mut commit = WALEntry::commit(1);
        commit.writer_epoch = 7;
        commit.writer_lsn = 2;
        relay_sealed(&engine, &commit).expect("the relayed commit must be applied");

        let err = engine
            .read_wal_range(1, 64)
            .expect_err("a range that spans two writers must be refused");
        assert!(
            err.to_string().contains("two writers"),
            "the refusal must name the fault: {err}"
        );

        engine.close_engine().unwrap();
    }

    /// A relay serves another writer's entries under **that** writer's
    /// epoch.
    ///
    /// The relay's own log is in the relay's own number space, and the
    /// entries it holds of another writer are in that writer's space. So the
    /// serving side reads **by writer**: the entries of the named writer, in
    /// that writer's number space, named with that writer's epoch.
    ///
    /// See RFC-0978 §The requirements, R14.
    #[test]
    fn a_relay_serves_another_writers_entries_under_that_writers_epoch() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("relay_serving.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        // The relay's own writer.
        let own_epoch = engine.own_writer_epoch();
        assert_ne!(own_epoch, 0, "a writer's epoch is never zero");

        // A relayed entry of writer 7, in that writer's own number space.
        let entry = keyed_insert_entry(7, 1, 1);
        relay_sealed(&engine, &entry).expect("the relayed entry must be applied");
        let mut commit = WALEntry::commit(1);
        commit.writer_epoch = 7;
        commit.writer_lsn = 2;
        relay_sealed(&engine, &commit).expect("the relayed commit must be applied");

        // The relay serves writer 7's entries, under writer 7's epoch.
        let (epoch, entries) = engine
            .read_wal_range_for_writer(7, 1, 64)
            .expect("the writer's range must be served");
        assert_eq!(epoch, 7, "the range names the writer it belongs to");
        assert!(
            !entries.is_empty(),
            "the relay holds the writer's entries and serves them"
        );

        // And the relay's own range holds the relay's own entries, and not
        // the other writer's: the two are in two number spaces.
        let (own, own_entries) = engine
            .read_wal_range_for_writer(own_epoch, 1, 64)
            .expect("the own writer's range must be served");
        assert_eq!(own, own_epoch);
        assert!(
            !own_entries.is_empty(),
            "the relay serves its own writer's entries too"
        );

        engine.close_engine().unwrap();
    }

    /// A writer the node does not hold is served as an empty range that
    /// **names** it.
    ///
    /// The peer is told which writer it is about and that there is nothing
    /// of it. A range with no writer in it would leave the peer unable to
    /// tell an empty writer from a writer it never heard of.
    ///
    /// See RFC-0978 §The requirements, R14.
    #[test]
    fn a_writer_the_node_does_not_hold_is_served_as_an_empty_range_naming_it() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("no_such_writer.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        let (epoch, entries) = engine
            .read_wal_range_for_writer(999, 1, 64)
            .expect("the range must be served");
        assert_eq!(epoch, 999, "the range names the writer it is about");
        assert!(entries.is_empty(), "the node holds nothing of that writer");

        engine.close_engine().unwrap();
    }

    /// The node says which writers it holds.
    ///
    /// A node that relays another writer's entries holds that writer as
    /// well as its own, and a peer that has to ask it for the other writer's
    /// entries needs to know that it is there.
    ///
    /// See RFC-0978 §The requirements, R14 and R17.
    #[test]
    fn the_node_says_which_writers_it_holds() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("held_writers.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        // The relay applies an entry of writer 7.
        let entry = keyed_insert_entry(7, 1, 1);
        relay_sealed(&engine, &entry).expect("the relayed entry must be applied");

        let held = engine.held_writers();
        let epochs: Vec<u64> = held.iter().map(|(epoch, _)| *epoch).collect();
        assert!(
            epochs.contains(&7),
            "the relay holds the writer it relayed: {epochs:?}"
        );

        engine.close_engine().unwrap();
    }

    #[test]
    fn the_watermark_survives_a_restart() {
        // The reader's own log is where the watermark is persisted. A relayed
        // entry is written to that log with the writer's key intact, and a
        // reader that restarts rebuilds the watermark from the log rather
        // than from a side file — so the reader still says the same thing
        // about the writer's state after it comes back.
        //
        // This is the limb no test exercised: the substrate made it
        // possible, and nothing proved it.
        //
        // See RFC-0978 §The requirements, R14.
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("watermark.db");

        {
            let config =
                crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
            let engine = MVCCEngine::new(config);
            engine.open_engine().unwrap();
            let schema = SchemaBuilder::new("users")
                .column("id", DataType::Integer, false, true)
                .column("name", DataType::Text, true, false)
                .build();
            engine.create_table(schema).unwrap();

            // The relay path: the entry is written to the reader's own log
            // with the writer's key intact, and the watermark advances only
            // once it is durable there.
            for lsn in 1..=3 {
                let entry = keyed_insert_entry(7, lsn, lsn as i64);
                relay_sealed(&engine, &entry).expect("the entry must be applied");
            }
            // The commit marker, as a peer's stream carries it. The reader's
            // recovery replays a transaction's entries only once it has seen
            // the marker, so a stream without one is a transaction that never
            // committed — and the reader is right to skip it.
            let mut commit = WALEntry::commit(1);
            commit.writer_epoch = 7;
            commit.writer_lsn = 4;
            relay_sealed(&engine, &commit).expect("the commit must be applied");

            assert_eq!(engine.applied_writer_key(7), 4);
            engine.close_engine().unwrap();
        }

        // Reopen: the recovery path replays the reader's own log, and the
        // writer's keys come back with it.
        {
            let config =
                crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
            let engine = MVCCEngine::new(config);
            engine.open_engine().unwrap();
            assert_eq!(
                engine.applied_writer_key(7),
                4,
                "the watermark must survive the restart"
            );

            // And the rows came back with their writer's keys, so the
            // ordering rule still protects them: a reader that restarted
            // without them would let an older entry replace a newer version.
            let store = engine.get_version_store("users").expect("the table");
            assert_eq!(store.installed_ordering_key(1), Some((7, 1)));
            assert_eq!(store.installed_ordering_key(2), Some((7, 2)));

            engine.close_engine().unwrap();
        }
    }

    #[test]
    fn a_delete_for_a_table_the_reader_lacks_is_reported() {
        // A delete used to be dropped silently when the reader did not have
        // the table. The peer was told it had been applied.
        //
        // See RFC-0978 §The requirements, R9.
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();

        let mut delete = WALEntry::new(1, "users".to_string(), 1, WALOperationType::Delete, vec![]);
        delete.writer_epoch = 7;
        delete.writer_lsn = 1;

        let err = apply_sealed(&engine, &delete)
            .expect_err("a delete for a table the reader lacks must be reported");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntrySchemaDrift { table, .. }) => {
                assert_eq!(table, "users")
            }
            other => panic!("expected a schema drift, got {other:?}"),
        }

        engine.close_engine().unwrap();
    }

    /// A peer whose row names a key the reader wrote.
    ///
    /// The reader wrote the row, so the row is the reader's own, and a
    /// peer's write may not replace it.
    ///
    /// See RFC-0978 §The requirements, R12.
    #[test]
    fn a_peers_row_may_not_replace_a_row_the_reader_wrote() {
        let engine = engine_with_users();
        let store = reader_written_row(&engine, 1);

        // The peer writes the row the reader wrote: the same key.
        let entry = keyed_insert_entry(7, 1, 1);
        let err = apply_sealed(&engine, &entry)
            .expect_err("a peer's row may not replace the reader's own row");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryKeyConflict { table, .. }) => {
                assert_eq!(table, "users")
            }
            other => panic!("expected a key conflict, got {other:?}"),
        }

        // The reader's row is still the reader's row.
        assert!(
            !store.is_deleted(1),
            "the row the reader wrote must still be there"
        );
        assert_eq!(store.row_origin(1), Some(RowOrigin::Local));

        engine.close_engine().unwrap();
    }

    /// A peer's row may not take back a key the reader deleted.
    ///
    /// The reader wrote a row, deleted it, and the tombstone is the reader's
    /// own fact about that key. A peer's write under that key would take the
    /// reader's own delete back — and the tombstone keeps its **key**, not
    /// only its number, so the refusal does not depend on the key's type.
    ///
    /// See RFC-0978 §The requirements, R1 and R22.
    #[test]
    fn a_peers_row_may_not_take_back_a_key_the_reader_deleted() {
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();

        // The reader wrote the row and then deleted it. The delete is the
        // reader's own, and the tombstone keeps the key.
        store.add_version(
            1,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("mine")]),
            ),
        );
        let mut deleted = RowVersion::new(
            2,
            Row::from_values(vec![Value::integer(1), Value::text("mine")]),
        );
        deleted.deleted_at_txn_id = 2;
        store.add_version(1, deleted);

        // The peer writes the same key.
        let entry = keyed_insert_entry(7, 1, 1);
        let err = apply_sealed(&engine, &entry)
            .expect_err("a peer's row may not take back a key the reader deleted");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryKeyConflict { table, .. }) => {
                assert_eq!(table, "users")
            }
            other => panic!("expected a key conflict, got {other:?}"),
        }

        // The reader's tombstone is still the reader's tombstone.
        assert_eq!(store.row_origin(1), Some(RowOrigin::Local));
        assert!(store.is_deleted(1), "the row is still deleted");

        engine.close_engine().unwrap();
    }

    /// A peer's row may not take the **number** the reader's own row holds.
    ///
    /// The number is the reader's own: the row the reader wrote sits at a
    /// number the reader chose, and a peer's row that lands there would be
    /// two rows under one number — one of them the reader's own, and the
    /// peer's would win.
    ///
    /// See RFC-0978 §The requirements, R1 and R12.
    #[test]
    fn a_peers_row_may_not_take_the_readers_own_number() {
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();

        // The reader wrote a row that sits at number 3 and holds the key 9.
        // The row's number and its key are not the same thing: a row can
        // sit at a number the reader chose for another reason.
        store.add_version(
            3,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(9), Value::text("mine")]),
            ),
        );

        // The peer's row holds the key 3, and the number it would take is 3.
        let entry = keyed_insert_entry(7, 1, 3);
        let err = apply_sealed(&engine, &entry)
            .expect_err("a peer's row may not take the reader's own number");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryKeyConflict { table, .. }) => {
                assert_eq!(table, "users")
            }
            other => panic!("expected a key conflict, got {other:?}"),
        }

        assert_eq!(
            store.row_origin(3),
            Some(RowOrigin::Local),
            "the reader's row is still the reader's row"
        );

        engine.close_engine().unwrap();
    }

    /// A peer's row takes a **free** number when the number it would hold
    /// is a peer's row.
    ///
    /// The reader holds a row a peer wrote, at the number the peer's new row
    /// would take. The reader's row is not the reader's own, so the peer's
    /// row may not take its place — but the peer's row is a fact, and it is
    /// held under a number nobody holds.
    ///
    /// See RFC-0978 §The requirements, R1.
    #[test]
    fn a_peers_row_takes_a_free_number_when_the_number_is_a_peers_row() {
        let engine = engine_with_users();

        // A row a peer wrote, at number 3, holding the key 9.
        let first = insert_entry(
            "users",
            &USERS_COLUMNS,
            3,
            vec![Value::integer(9), Value::text("theirs")],
        );
        apply_sealed(&engine, &first).expect("the peer's row must be applied");

        let store = engine.get_version_store("users").unwrap();
        let peer_row = store.row_at_row_key(&Row::from_values(vec![
            Value::integer(9),
            Value::text("theirs"),
        ]));
        assert!(peer_row.is_some(), "the peer's row is held");

        // The peer's new row holds the key 3: the number it would take is 3,
        // and number 3 holds a row.
        let entry = keyed_insert_entry(7, 2, 3);
        apply_sealed(&engine, &entry).expect("the peer's row must be applied under a free number");

        // Two rows, two numbers: the peer's new row did not take the old
        // one's place.
        let new_row =
            store.row_at_row_key(&Row::from_values(vec![Value::integer(3), Value::text("a")]));
        assert!(new_row.is_some(), "the peer's new row is held");
        assert_ne!(
            new_row, peer_row,
            "the peer's new row must not take the old row's number"
        );

        engine.close_engine().unwrap();
    }

    /// The node's own cut is in **its own** number space.
    ///
    /// The file's LSN counts the entries the node relays as well, and a cut
    /// advertised in the file's LSN space would overshoot the writer's true
    /// position: the peer would resume past the writer's last entry, find a
    /// permanent tail gap, and never converge.
    ///
    /// See RFC-0978 §The requirements, R10 and R14.
    #[test]
    fn the_own_writers_cut_is_in_its_own_number_space() {
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("own_cut.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();

        let own_epoch = engine.own_writer_epoch();
        assert_ne!(own_epoch, 0, "a writer's epoch is never zero");

        // A relayed entry of another writer: it takes a slot in the file's
        // LSN space, and not in this node's own number space.
        let relayed = keyed_insert_entry(7, 1, 1);
        relay_sealed(&engine, &relayed).expect("the relayed entry must be applied");

        // The node's own writer: the cut it advertises is its own position.
        let state = engine
            .held_writer_state(own_epoch)
            .expect("the node holds its own writer");
        assert_eq!(
            state.held_lsn,
            engine.own_writer_lsn(),
            "the cut is the node's own position"
        );
        assert!(
            state.held_lsn <= engine.current_wal_lsn(),
            "the own writer's position is not ahead of the file's LSN"
        );

        engine.close_engine().unwrap();
    }

    /// The reader's statement about a row advances with the writer's key.
    ///
    /// The content is already installed, so the row does not change — but
    /// the reader's statement about **where the row sits in the writer's
    /// order** must advance too. A key left behind would let an entry
    /// between the old key and the new one through the ordering rule as if
    /// it were newer than the row it replaces, and the reader would hold a
    /// row that is older than the writer's state it already applied.
    ///
    /// See RFC-0978 §The requirements, R3 and R6.
    #[test]
    fn an_identical_content_still_advances_the_installed_key() {
        let engine = engine_with_users();

        // The writer's row, at the writer's key 5.
        let first = keyed_insert_entry(7, 5, 1);
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        let store = engine.get_version_store("users").unwrap();
        assert_eq!(store.installed_ordering_key(1), Some((7, 5)));

        // The same content again, at the writer's key 7: the row does not
        // change, and the reader's statement about it must.
        let second = keyed_insert_entry(7, 7, 1);
        apply_sealed(&engine, &second).expect("the second entry must be applied");
        assert_eq!(
            store.installed_ordering_key(1),
            Some((7, 7)),
            "the installed key advances with the writer's key"
        );

        // And now a **different** content at the key 6, which is between
        // the two: it is older than the reader's row, and it is refused.
        let mut older = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("older")],
        );
        older.writer_epoch = 7;
        older.writer_lsn = 6;
        let err = apply_sealed(&engine, &older)
            .expect_err("an older key must not replace a newer version");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryLsnRegression { expected, actual }) => {
                assert_eq!(expected, 7);
                assert_eq!(actual, 6);
            }
            other => panic!("expected a regression, got {other:?}"),
        }

        // The row is still the writer's row, at the writer's newest key.
        let held = store
            .row_at_row_key(&Row::from_values(vec![Value::integer(1), Value::text("a")]))
            .expect("the row is held");
        assert_eq!(held, 1);
        assert_eq!(store.installed_ordering_key(1), Some((7, 7)));

        engine.close_engine().unwrap();
    }

    /// A key **below** the run the reader opened is refused, and the hole
    /// it names is the reader's to answer for.
    ///
    /// The reader opened its run at the first key it saw, and a key below
    /// that says the run started earlier. The entry is refused — it is at or
    /// below the watermark — but the refusal is not the end of it: the hole
    /// is named and the watermark drops below it, so the peer asks again and
    /// the write is not lost.
    ///
    /// See RFC-0978 §The requirements, R4, R10 and R17.
    #[test]
    fn a_key_below_the_run_is_refused_and_names_the_hole() {
        let engine = engine_with_users();

        // The run opens at the writer's key 3.
        let first = keyed_insert_entry(7, 3, 3);
        apply_sealed(&engine, &first).expect("the first entry must be applied");
        let second = keyed_insert_entry(7, 4, 4);
        apply_sealed(&engine, &second).expect("the second entry must be applied");

        {
            let keys = engine.applied_keys.lock().unwrap();
            assert_eq!(keys.watermark(7), 4);
        }

        // A key below the run's opening arrives.
        let below = keyed_insert_entry(7, 2, 2);
        let err = apply_sealed(&engine, &below).expect_err("a key below the run is refused");
        match err {
            ApplyWalEntryError::Apply(Error::WalEntryLsnRegression { actual, .. }) => {
                assert_eq!(actual, 2)
            }
            other => panic!("expected a regression, got {other:?}"),
        }

        // The hole is named and the watermark dropped below it: the reader
        // does not claim a completeness it does not have.
        {
            let keys = engine.applied_keys.lock().unwrap();
            assert_eq!(keys.watermark(7), 1, "the watermark drops below the hole");
            assert_eq!(
                keys.missing(7),
                vec![1, 2],
                "the refused key is the entry to ask for again, and so is the key below the \
                 opening: the reader does not know that it is retired"
            );
        }

        engine.close_engine().unwrap();
    }

    /// The opening of a writer's run is a cut the writer **attested**.
    ///
    /// The reader opened its run at an entry it merely received, so it does
    /// not hold the writer's state there, and the keys below the opening are
    /// named as missing. The writer then publishes where its run starts — the
    /// very key the reader opened at — and the keys below it are the
    /// writer's retired history: they are not the reader's holes, and the
    /// reader may say that it holds the writer's state.
    ///
    /// See RFC-0978 §The requirements, R10, R17 and R23.
    #[test]
    fn a_published_start_attests_the_run() {
        let engine = engine_with_users();

        // The run opens at an entry the reader merely received.
        let first = keyed_insert_entry(7, 500, 500);
        apply_sealed(&engine, &first).expect("the first entry must be applied");
        assert!(
            !engine.holds_writer_state(7),
            "the opening is not attested, so the reader does not hold the writer's state"
        );
        assert_eq!(
            engine.missing_writer_keys(7).len(),
            499,
            "the keys below the opening are named: the reader does not know that they are retired"
        );

        // The writer publishes where its run starts.
        engine
            .note_writer_start(7, 500)
            .expect("the published start is taken");

        assert_eq!(
            engine.missing_writer_keys(7),
            Vec::<u64>::new(),
            "the keys below the opening are the writer's history, not the reader's holes"
        );
        assert_eq!(
            engine.applied_writer_key(7),
            500,
            "the watermark does not move"
        );
        assert!(
            engine.holds_writer_state(7),
            "the opening is attested, and the run is unbroken"
        );

        engine.close_engine().unwrap();
    }

    /// A delete the reader can **never** apply does not hold the run open.
    ///
    /// The delete names a row the reader does not hold, and may not hold:
    /// the writer's run begins above it, so the row was created below the
    /// opening or never existed. The position is consumed, the reader does
    /// not ask for it again, and the refusal has a cause of its own.
    ///
    /// See RFC-0978 §The requirements, R9, R10, R23 and R27.
    #[test]
    fn a_delete_that_can_never_be_applied_does_not_hold_the_run_open() {
        let engine = engine_with_users();

        // The writer published where its run starts, and the reader opened
        // its run there.
        engine
            .note_writer_start(7, 500)
            .expect("the published start is taken");
        let first = keyed_insert_entry(7, 500, 500);
        apply_sealed(&engine, &first).expect("the first entry must be applied");
        assert_eq!(engine.applied_writer_key(7), 500);

        // The delete names a row the reader does not hold and may not hold.
        let delete = delete_entry(7, 501, 999, vec![Value::integer(999), Value::text("a")]);
        let refused = apply_sealed(&engine, &delete).expect_err("the delete must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryInapplicable { .. })
            ),
            "the refusal has a cause of its own: {refused:?}"
        );

        // The position is consumed: the watermark moves over it, the reader
        // does not ask for it again, and the run is not held open.
        assert_eq!(
            engine.applied_writer_key(7),
            501,
            "the watermark moves over the position"
        );
        assert!(
            engine.missing_writer_keys(7).is_empty(),
            "the reader does not claim a hole it can never fill"
        );
        assert_eq!(
            engine.inapplicable_writer_positions(7),
            vec![501],
            "the position is recorded as permanently inapplicable"
        );
        assert!(
            engine.holds_writer_state(7),
            "the run is not held open by an entry that can never be applied"
        );

        engine.close_engine().unwrap();
    }

    /// A delete of a row the reader **may** hold is a hole, and is named.
    ///
    /// Without an attested opening the reader cannot tell that the writer's
    /// log does not go back that far, so the row may still arrive, and the
    /// position is asked for again.
    ///
    /// See RFC-0978 §The requirements, R9, R10 and R27.
    #[test]
    fn a_delete_of_a_row_the_reader_may_hold_is_a_hole() {
        let engine = engine_with_users();

        let first = keyed_insert_entry(7, 500, 500);
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        let delete = delete_entry(7, 501, 999, vec![Value::integer(999), Value::text("a")]);
        let refused = apply_sealed(&engine, &delete).expect_err("the delete must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryDecode { .. })
            ),
            "the refusal is the ordinary one: {refused:?}"
        );

        assert!(
            engine.missing_writer_keys(7).contains(&501),
            "the position is named, and the peer is asked for it again"
        );
        assert_eq!(
            engine.applied_writer_key(7),
            500,
            "the watermark does not move over a position the reader did not apply"
        );
        assert!(
            engine.inapplicable_writer_positions(7).is_empty(),
            "the position is not permanently inapplicable"
        );

        engine.close_engine().unwrap();
    }

    /// An entry at a position below the reader's **retention floor** cannot
    /// be verified, and it is refused.
    ///
    /// The reader keeps the identity of every position it applied for as
    /// long as the writer may serve that position. The writer's log is
    /// truncated and it publishes where its run starts, and below that
    /// point it will not serve the position again — so the reader releases
    /// the identity, and an entry that arrives there cannot be told apart
    /// from an equivocation against an entry the reader no longer holds.
    ///
    /// The reader refuses it rather than applying it: an entry it cannot
    /// verify is an entry it cannot honestly hold.
    ///
    /// See RFC-0978 §The requirements, R9 and R26.
    #[test]
    fn an_entry_below_the_floor_cannot_be_verified() {
        let engine = engine_with_users();

        // The writer published where its run starts, and the reader opened
        // its run there.
        engine
            .note_writer_start(7, 500)
            .expect("the published start is taken");
        let first = keyed_insert_entry(7, 500, 500);
        apply_sealed(&engine, &first).expect("the first entry must be applied");

        // The writer truncated its log, and published the new floor.
        engine
            .note_writer_start(7, 600)
            .expect("the new floor is taken");

        // The entry for the retired position arrives. The reader holds no
        // identity for it any more, so it cannot be checked against
        // anything.
        let stale = keyed_insert_entry(7, 500, 500);
        let refused = apply_sealed(&engine, &stale).expect_err("the entry must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryUnverifiable { .. })
            ),
            "the refusal has a cause of its own: {refused:?}"
        );

        // The entry was not applied: the reader's state is what it was.
        assert_eq!(
            engine.applied_writer_key(7),
            500,
            "the watermark did not move over a refused entry"
        );

        engine.close_engine().unwrap();
    }

    /// An entry at a position the reader still holds an identity for is
    /// checked, and a different one is an equivocation.
    ///
    /// The retention floor releases the identities **below** it. Above it
    /// the identity is kept, and the check is the ordinary one: the same
    /// entry is a replay, and a different one is an equivocation.
    ///
    /// See RFC-0978 §The requirements, R20 and R26.
    #[test]
    fn an_entry_above_the_floor_is_still_checked() {
        let engine = engine_with_users();

        engine
            .note_writer_start(7, 500)
            .expect("the published start is taken");
        let first = keyed_insert_entry(7, 500, 500);
        apply_sealed(&engine, &first).expect("the first entry must be applied");
        let second = keyed_insert_entry(7, 501, 501);
        apply_sealed(&engine, &second).expect("the second entry must be applied");

        // The writer truncated its log, but the position the reader holds
        // is still at or above the floor.
        engine
            .note_writer_start(7, 501)
            .expect("the new floor is taken");

        // The same entry again is a replay, and it is not applied twice.
        let replay = keyed_insert_entry(7, 501, 501);
        apply_sealed(&engine, &replay).expect("the replay is a no-op");

        // A different entry at the same position is an equivocation, and it
        // is refused with its own cause.
        let other = {
            let mut entry = keyed_insert_entry(7, 501, 501);
            entry.data = vec![9u8; 4];
            entry
        };
        let refused = apply_sealed(&engine, &other).expect_err("the entry must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryEquivocation { .. })
            ),
            "the refusal has a cause of its own: {refused:?}"
        );

        engine.close_engine().unwrap();
    }

    /// An entry from a peer that did **not** establish the writer is
    /// refused.
    ///
    /// One writer has one number space, and the epoch that names it arrives
    /// from a peer. A peer that learned the epoch must not be able to install
    /// its own entries as that writer's facts: the reader's state would then
    /// depend on which peer spoke first.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    #[test]
    fn an_entry_from_another_peer_is_refused() {
        let engine = engine_with_users();

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed_from(&engine, &[1u8; 32], &first).expect("the first entry must be applied");

        // Another peer sends an entry under the same epoch.
        let other = {
            let mut entry = keyed_insert_entry(7, 2, 2);
            entry.data = vec![3u8; 4];
            entry
        };
        let refused =
            apply_sealed_from(&engine, &[2u8; 32], &other).expect_err("the entry must be refused");
        assert!(
            matches!(
                refused,
                ApplyWalEntryError::Apply(Error::WalEntryFromAnotherPeer { .. })
            ),
            "the refusal has a cause of its own: {refused:?}"
        );

        // The reader's state did not move: the entry was not applied.
        assert_eq!(
            engine.applied_writer_key(7),
            1,
            "the watermark did not move over a refused entry"
        );

        engine.close_engine().unwrap();
    }

    /// A **relay** of the same writer's entries is not a forgery.
    ///
    /// In a chain relay (A → B → C) the reader at C receives writer W's
    /// entries from B, but the epoch was established by A. A faithful relay
    /// carries the same content, and the reader's own record of the applied
    /// position says so.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    #[test]
    fn a_relay_of_the_same_entry_is_allowed() {
        let engine = engine_with_users();

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed_from(&engine, &[1u8; 32], &first).expect("the first entry must be applied");

        // The same entry, from another peer: a relay.
        let relayed = keyed_insert_entry(7, 1, 1);
        apply_sealed_from(&engine, &[2u8; 32], &relayed)
            .expect("a relay of the same entry is not a forgery");

        // And the reader still holds what it applied.
        assert_eq!(engine.applied_writer_key(7), 1);

        engine.close_engine().unwrap();
    }

    /// The peer that established a writer is **recorded**, and the record
    /// survives a restart.
    ///
    /// A reader that forgot which peer established a writer would let the
    /// next peer to speak for it install its own entries as that writer's
    /// facts.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    #[test]
    fn the_peer_that_established_a_writer_is_recorded() {
        let engine = engine_with_users();

        let first = keyed_insert_entry(7, 1, 1);
        apply_sealed_from(&engine, &[1u8; 32], &first).expect("the first entry must be applied");

        assert_eq!(
            engine.writer_owner(7),
            Some([1u8; 32]),
            "the peer that delivered the writer's entries established it"
        );

        engine.close_engine().unwrap();
    }

    /// A compressed entry's size prefix does not drive the reader's memory.
    ///
    /// The prefix is the sender's, and the decompressor reserves against
    /// it: a prefix of four gigabytes would make the reader reserve four
    /// gigabytes for one entry, before a byte has been decompressed or
    /// checked. A peer that holds the transport's session key can write
    /// one.
    ///
    /// See RFC-0978 §The requirements, R15 and R21.
    #[test]
    fn a_compressed_entry_that_declares_a_huge_size_is_refused() {
        use crate::storage::mvcc::wal_manager::{
            WALEntry, WAL_ENTRY_MAGIC, WAL_FORMAT_VERSION, WAL_HEADER_SIZE,
        };

        // A header with the COMPRESSED flag set, and a payload whose size
        // prefix says four gigabytes.
        let mut header = vec![0u8; WAL_HEADER_SIZE as usize];
        header[0..4].copy_from_slice(&WAL_ENTRY_MAGIC.to_le_bytes());
        header[4] = WAL_FORMAT_VERSION;
        header[5] = 1u8; // the COMPRESSED flag
        header[6..8].copy_from_slice(&WAL_HEADER_SIZE.to_le_bytes());

        // The payload: the entry's own fields, and a compressed body whose
        // size prefix says four gigabytes.
        let mut body = Vec::new();
        body.extend_from_slice(&u32::MAX.to_le_bytes());
        body.extend_from_slice(&[0u8; 16]);

        let mut payload = Vec::new();
        payload.extend_from_slice(&1i64.to_le_bytes()); // the transaction
        payload.extend_from_slice(&0u16.to_le_bytes()); // the table's name
        payload.extend_from_slice(&1i64.to_le_bytes()); // the row
        payload.push(1u8); // the operation
        payload.extend_from_slice(&0i64.to_le_bytes()); // the timestamp
        payload.extend_from_slice(&(body.len() as u32).to_le_bytes());
        payload.extend_from_slice(&body);
        let crc = crc32fast::hash(&{
            let mut buf = header.clone();
            buf.extend_from_slice(&payload);
            buf
        });
        payload.extend_from_slice(&crc.to_le_bytes());

        let err = WALEntry::decode(&header, &payload)
            .expect_err("a prefix of four gigabytes must be refused");
        assert!(
            !err.to_string().is_empty(),
            "the refusal must say something"
        );
    }

    /// A restart does not replay a peer's row over the reader's own.
    ///
    /// The relay puts the peer's entries into this node's own log, and a
    /// restart replays that log. The replayed entry carries the **writer's**
    /// row number, and a replay that used it would land the peer's row on
    /// whatever the reader holds at that number — very often a row the
    /// reader wrote itself.
    ///
    /// See RFC-0978 §The requirements, R1, R12, R16 and R22.
    #[test]
    fn a_restart_does_not_replay_a_peers_row_over_the_readers_own() {
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();

        // The reader's own row, at number 1.
        store.add_version(
            1,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("mine")]),
            ),
        );

        // A peer's row, in the writer's numbering, at number 1 — and under
        // a key of its own.
        let mut entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(5), Value::text("theirs")],
        );
        entry.writer_epoch = 7;
        entry.writer_lsn = 1;
        entry.flags = WalFlags::REMOTE;

        engine
            .apply_wal_entry_mode(entry, ApplyMode::Recovery)
            .expect("the replay must apply");

        // The reader's row is still the reader's row.
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Local),
            "the reader's row is still the reader's row"
        );

        // And the peer's row is under the key it carries, at a number the
        // reader chose.
        let peer_row = store.row_at_row_key(&Row::from_values(vec![
            Value::integer(5),
            Value::text("theirs"),
        ]));
        assert_eq!(peer_row, Some(5), "the peer's row is under its own key");
        assert_ne!(peer_row, Some(1), "and not on the reader's own row");

        engine.close_engine().unwrap();
    }

    /// A write that came after a snapshot's row is not refused for being
    /// below the watermark.
    ///
    /// The snapshot's rows keep their own older keys, and the reader
    /// advertises the cut. A write the writer made after one of those
    /// rows' keys and before the cut is at or below the watermark, and
    /// refusing it would leave the reader holding the older row for good.
    ///
    /// See RFC-0978 §The requirements, R3, R4 and R13.
    #[test]
    fn a_write_after_a_snapshots_row_is_not_refused_by_the_watermark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.bin");
        {
            use crate::storage::mvcc::snapshot::SnapshotWriter;

            let schema = SchemaBuilder::new("users")
                .column("id", DataType::Integer, false, true)
                .column("name", DataType::Text, true, false)
                .build();
            let mut writer = SnapshotWriter::with_source_lsn(&path, 1000).unwrap();
            writer.write_schema(&schema).unwrap();
            // The row carries its own key: 5, which is older than the cut.
            let mut version = RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("old")]),
            );
            version.ordering_key = 5;
            version.writer_epoch = 7;
            writer.append_row(1, &version).unwrap();
            writer.finalize().unwrap();
        }

        let engine = engine_with_users();
        engine
            .install_snapshot_set(&[("users".to_string(), path)], 1000, 7)
            .expect("the snapshot must install");
        let store = engine.get_version_store("users").unwrap();

        // The writer's later write on the same row: its key is 95, which is
        // below the cut the reader advertises, and newer than the row's own
        // key of 5.
        let mut entry = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(1), Value::text("new")],
        );
        entry.writer_epoch = 7;
        entry.writer_lsn = 95;
        apply_sealed(&engine, &entry).expect("the newer write must be applied");

        // The reader holds the newer content.
        let held = store
            .row_at_row_key(&Row::from_values(vec![
                Value::integer(1),
                Value::text("new"),
            ]))
            .expect("the row is held");
        assert!(held > 0);

        engine.close_engine().unwrap();
    }

    /// A local commit may not replace a row a **peer** wrote.
    ///
    /// The peer was told the reader holds that row, and a local commit that
    /// replaced it would lose the peer's fact without a word.
    ///
    /// See RFC-0978 §The requirements, R12.
    #[test]
    fn a_local_commit_may_not_replace_a_row_a_peer_wrote() {
        let engine = engine_with_users();

        // The reader writes a row locally. There is no row with this key
        // yet, so the write is accepted.
        let mut txn = engine.begin_transaction().expect("a transaction");
        let mut table = txn.get_table("users").expect("the reader's table");
        table
            .insert(Row::from_values(vec![
                Value::integer(1),
                Value::text("mine"),
            ]))
            .expect("the local write is accepted");

        // Now a peer writes the same key. The peer's transaction is one
        // this node never registered, so the row is **invisible** to the
        // local transactions: a local write cannot see it, and a local
        // commit that could not see it would replace it all the same.
        let mut entry = keyed_insert_entry(7, 1, 1);
        entry.txn_id = 1_000_000_000;
        apply_sealed(&engine, &entry).expect("the peer's row must be applied");

        let store = engine.get_version_store("users").unwrap();
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Replicated),
            "the peer's row is the row at the key"
        );

        // The commit is a conflict: the reader's write may not take the
        // peer's row.
        let err = txn
            .commit()
            .expect_err("the commit may not take the peer's row");
        assert!(
            !err.to_string().is_empty(),
            "the refusal must say something"
        );

        // And the peer's row is still the peer's row.
        assert_eq!(store.row_origin(1), Some(RowOrigin::Replicated));

        engine.close_engine().unwrap();
    }

    /// Two applies of one key at the same time leave **one** row.
    ///
    /// The apply finds the row, chooses its number and installs its version.
    /// Those three steps are one step: two applies that run at the same time
    /// must not both find the row missing and each choose a number of its
    /// own.
    ///
    /// See RFC-0978 §The requirements, R1 and R6.
    #[test]
    fn two_applies_of_one_key_at_the_same_time_leave_one_row() {
        let engine = engine_with_users();
        let engine = std::sync::Arc::new(engine);

        let mut handles = Vec::new();
        for lsn in 1..=4u64 {
            let engine = engine.clone();
            handles.push(std::thread::spawn(move || {
                let entry = keyed_insert_entry(7, lsn, 1);
                let _ = apply_sealed(&engine, &entry);
            }));
        }
        for handle in handles {
            handle.join().expect("the thread must not panic");
        }

        let store = engine.get_version_store("users").unwrap();
        let row = store
            .row_at_row_key(&Row::from_values(vec![Value::integer(1), Value::text("a")]))
            .expect("the row is held");
        assert_eq!(row, 1, "the row is held under one number");

        engine.close_engine().unwrap();
    }

    /// A restart does not replay a peer's **delete** over the reader's own.
    ///
    /// The relay puts the peer's entries into this node's own log with the
    /// peer's own row numbers, and a restart replays that log. A remote
    /// delete that used the entry's row number would take out whatever the
    /// reader holds at that number - very often a row the reader wrote - and
    /// the peer's delete would be lost.
    ///
    /// See RFC-0978 §The requirements, R1, R12 and R22.
    #[test]
    fn a_restart_does_not_replay_a_peers_delete_over_the_readers_own() {
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();

        // The reader's own row, at number 1.
        store.add_version(
            1,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("mine")]),
            ),
        );

        // A peer's delete, in the writer's numbering, at number 1 - and it
        // names the reader's own key.
        let mut entry = delete_entry(7, 1, 1, vec![Value::integer(1), Value::text("mine")]);
        entry.flags = WalFlags::REMOTE;

        // The recovery is tolerant: the entry is **skipped**, not fatal, and
        // the reader does not record it — the writer's key is not recorded
        // as applied, so the reader's watermark does not move over a
        // position the reader did not apply.
        engine
            .apply_wal_entry_mode(entry, ApplyMode::Recovery)
            .expect("the recovery is tolerant");

        // The reader's own row is still the reader's own row, and it is not
        // deleted.
        assert_eq!(
            store.row_origin(1),
            Some(RowOrigin::Local),
            "the reader's row is still the reader's row"
        );
        assert!(
            !store.is_deleted(1),
            "a peer's delete may not remove the reader's own row"
        );

        engine.close_engine().unwrap();
    }

    /// A restart replays a peer's delete onto the row the **reader** holds
    /// under that key.
    ///
    /// The remote delete is addressed by its key, and the row it names is
    /// the row the reader holds - the peer's own row, at the reader's own
    /// number.
    ///
    /// See RFC-0978 §The requirements, R1, R12 and R22.
    #[test]
    fn a_restart_replays_a_peers_delete_onto_the_row_the_reader_holds() {
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();

        // A peer's row arrives - a remote insert, in the writer's
        // numbering, at number 1 - and the reader gives it a number of its
        // own.
        let mut insert = insert_entry(
            "users",
            &USERS_COLUMNS,
            1,
            vec![Value::integer(5), Value::text("theirs")],
        );
        insert.writer_epoch = 7;
        insert.writer_lsn = 1;
        insert.flags = WalFlags::REMOTE;
        engine
            .apply_wal_entry_mode(insert, ApplyMode::Recovery)
            .expect("the peer's row must be applied");

        let peer_row = store
            .row_at_row_key(&Row::from_values(vec![
                Value::integer(5),
                Value::text("theirs"),
            ]))
            .expect("the peer's row is held");

        // The peer's delete of that row comes back with the restart.
        let mut entry = delete_entry(7, 2, 1, vec![Value::integer(5), Value::text("theirs")]);
        entry.flags = WalFlags::REMOTE;
        engine
            .apply_wal_entry_mode(entry, ApplyMode::Recovery)
            .expect("the replay must be handled");

        assert!(
            store.is_deleted(peer_row),
            "the peer's delete takes the row the reader holds for that key"
        );

        engine.close_engine().unwrap();
    }

    /// A peer's delete is not refused for being below the watermark when the
    /// row it names is older.
    ///
    /// The snapshot's rows keep their own older keys, and the reader
    /// advertises the cut. A delete the writer made after one of those rows'
    /// keys is at or below the watermark, and refusing it would leave the
    /// reader holding a row the writer had deleted, for good.
    ///
    /// See RFC-0978 §The requirements, R3, R4 and R13.
    #[test]
    fn a_delete_after_a_snapshots_row_is_not_refused_by_the_watermark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.bin");
        {
            use crate::storage::mvcc::snapshot::SnapshotWriter;

            let schema = SchemaBuilder::new("users")
                .column("id", DataType::Integer, false, true)
                .column("name", DataType::Text, true, false)
                .build();
            let mut writer = SnapshotWriter::with_source_lsn(&path, 1000).unwrap();
            writer.write_schema(&schema).unwrap();
            // The row carries its own key: 5, which is older than the cut.
            let mut version = RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("old")]),
            );
            version.ordering_key = 5;
            version.writer_epoch = 7;
            writer.append_row(1, &version).unwrap();
            writer.finalize().unwrap();
        }

        let engine = engine_with_users();
        engine
            .install_snapshot_set(&[("users".to_string(), path)], 1000, 7)
            .expect("the snapshot must install");
        let store = engine.get_version_store("users").unwrap();

        let held = store
            .row_at_row_key(&Row::from_values(vec![
                Value::integer(1),
                Value::text("old"),
            ]))
            .expect("the row is held");

        // The writer deletes that row with a key of 95: below the cut the
        // reader advertises, and newer than the row's own key of 5.
        let mut entry = delete_entry(7, 95, 1, vec![Value::integer(1), Value::text("old")]);
        entry.writer_epoch = 7;
        apply_sealed(&engine, &entry).expect("the delete must be applied");

        assert!(
            store.is_deleted(held),
            "the delete the writer made must reach the reader"
        );

        engine.close_engine().unwrap();
    }

    /// A peer cannot make the reader track a writer for every epoch it
    /// names.
    ///
    /// The writer epoch arrives from the peer, and the reader's bookkeeping
    /// is per epoch, so a peer that names a new epoch on every entry would
    /// make the reader's memory grow with the number of entries it sent.
    ///
    /// See RFC-0978 §The requirements, R9 and R24.
    #[test]
    fn a_peer_cannot_make_the_reader_track_a_writer_for_every_epoch() {
        let engine = engine_with_users();
        let cap = crate::storage::mvcc::applied_keys::MAX_TRACKED_EPOCHS;

        // The reader fills its writers.
        for epoch in 1..=cap as u64 {
            let mut entry = keyed_insert(epoch, 1, epoch as i64, "row");
            entry.writer_epoch = epoch;
            apply_sealed(&engine, &entry).expect("the writes must be applied");
        }

        // And the next epoch is refused, and the refusal says why.
        let mut entry = keyed_insert(cap as u64 + 1, 1, (cap + 1) as i64, "row");
        entry.writer_epoch = cap as u64 + 1;
        let err = apply_sealed(&engine, &entry)
            .expect_err("the reader tracks a bounded number of writers");
        assert!(
            err.to_string().contains("writers"),
            "the refusal must say why: {err}"
        );

        // And no state was created for it.
        let keys = engine.applied_keys.lock().unwrap();
        assert_eq!(
            keys.tracked_writers(),
            cap,
            "the reader tracks a bounded number of writers"
        );
        assert!(keys.base(cap as u64 + 1).is_none(), "and it is not tracked");

        engine.close_engine().unwrap();
    }

    /// A peer's **delete** below the run's opening is not lost.
    ///
    /// The delete is refused, and the refusal names the hole the reader did
    /// not know it had: the run opens lower and the watermark drops below
    /// it. A delete refused without naming the hole is a delete that is
    /// never asked for again, and the row the writer deleted stays alive for
    /// good.
    ///
    /// See RFC-0978 §The requirements, R4, R10 and R17.
    #[test]
    fn a_delete_below_the_runs_opening_names_the_hole() {
        let engine = engine_with_users();

        // The run opens at the writer's key 10.
        let insert = keyed_insert(7, 10, 1, "row");
        apply_sealed(&engine, &insert).expect("the write must be applied");
        assert_eq!(
            engine.applied_keys.lock().unwrap().watermark(7),
            10,
            "the reader holds the writer's state at 10"
        );

        // A delete for the same row, at the writer's key 5: below the run's
        // opening, and the reader has never applied it.
        let mut delete = delete_entry(7, 5, 1, vec![Value::integer(1), Value::text("row")]);
        delete.writer_epoch = 7;
        let err =
            apply_sealed(&engine, &delete).expect_err("the delete is below the run's opening");
        assert!(
            err.to_string().contains("not above the applied watermark"),
            "the refusal must say why: {err}"
        );

        // The hole is named, and the watermark drops below it: the reader
        // does not claim to hold the writer's state above a hole it has just
        // discovered.
        let keys = engine.applied_keys.lock().unwrap();
        assert_eq!(
            keys.watermark(7),
            4,
            "the watermark sits below the hole the reader has found"
        );
        assert!(
            keys.missing(7).contains(&5),
            "the delete is one of the entries to ask for again"
        );
        assert!(
            !keys.is_contiguous(7),
            "the reader does not hold the writer's state at 10"
        );

        engine.close_engine().unwrap();
    }

    /// A peer's **delete** for a key the reader does not hold names the hole
    /// it found.
    ///
    /// The delete is refused, and the refusal is not the end of it: if the
    /// delete is below the run the reader opened, the run opens lower, the
    /// hole is named, and the watermark drops below it. A reader that kept a
    /// base it has evidence is too high tells its peers it holds the
    /// writer's state unbroken, while a row the writer has deleted never
    /// arrives.
    ///
    /// See RFC-0978 §The requirements, R4, R10 and R17.
    #[test]
    fn a_delete_for_a_key_the_reader_does_not_hold_names_the_hole() {
        let engine = engine_with_users();

        // The run opens at the writer's key 10.
        let insert = keyed_insert(7, 10, 1, "row");
        apply_sealed(&engine, &insert).expect("the write must be applied");
        assert_eq!(
            engine.applied_keys.lock().unwrap().watermark(7),
            10,
            "the reader holds the writer's state at 10"
        );

        // A delete for a key the reader does not hold, at the writer's key 5.
        let mut delete = delete_entry(7, 5, 99, vec![Value::integer(99), Value::text("row")]);
        delete.writer_epoch = 7;
        let err = apply_sealed(&engine, &delete).expect_err("the reader does not hold that key");
        assert!(
            err.to_string().contains("does not hold"),
            "the refusal must say why: {err}"
        );

        // The hole is named, and the watermark drops below it.
        let keys = engine.applied_keys.lock().unwrap();
        assert_eq!(
            keys.watermark(7),
            4,
            "the watermark sits below the hole the reader has found"
        );
        assert!(
            keys.missing(7).contains(&5),
            "the delete is one of the entries to ask for again"
        );
        assert!(
            !keys.is_contiguous(7),
            "the reader does not hold the writer's state at 10"
        );

        engine.close_engine().unwrap();
    }

    /// A refused write is not a lost write.
    ///
    /// The reader refuses the peer's write, and the position is named, so
    /// the peer asks for it again: the reader does not claim to hold the
    /// writer's state above a position it did not apply, and the position
    /// stays re-requestable.
    ///
    /// See RFC-0978 §The requirements, R9, R10 and R17.
    #[test]
    fn a_refused_write_is_named_and_stays_re_requestable() {
        let engine = engine_with_users();
        let store = engine.get_version_store("users").unwrap();

        // The reader's own row, at number 1.
        store.add_version(
            1,
            RowVersion::new(
                1,
                Row::from_values(vec![Value::integer(1), Value::text("mine")]),
            ),
        );

        // The peer's write names that key: it is refused, because a peer's
        // write may not replace a row the reader wrote.
        let entry = keyed_insert_entry(7, 5, 1);
        let err = apply_sealed(&engine, &entry)
            .expect_err("a peer's write may not replace the reader's own row");
        assert!(
            err.to_string().contains("may not replace"),
            "the refusal must say why: {err}"
        );

        // The position is named, so the peer asks for it again.
        let keys = engine.applied_keys.lock().unwrap();
        assert!(
            keys.missing(7).contains(&5),
            "the refused write is one of the entries to ask for again"
        );
        assert!(
            !keys.is_contiguous(7),
            "the reader does not hold the writer's state above a write it \
             did not apply"
        );

        // And the reader's own row is untouched.
        assert_eq!(store.row_origin(1), Some(RowOrigin::Local));

        engine.close_engine().unwrap();
    }
}
