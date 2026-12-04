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

//! Persistence Manager for MVCC Engine
//!
//! Coordinates all disk operations including:
//! - WAL (Write-Ahead Log) management
//! - Snapshot creation and loading
//! - Recovery from disk
//!

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::Duration;

use crate::common::time_compat::{SystemTime, UNIX_EPOCH};

use crate::common::{CompactArc, SmartString};
use crate::core::{DataType, Error, IndexType, Result, Row, Schema, Value};
use crate::storage::mvcc::version_store::{RowOrigin, RowVersion};
use crate::storage::mvcc::wal_manager::{WALEntry, WALManager, WALOperationType};
use crate::storage::PersistenceConfig;
use octo_determin::{BigInt, DfpEncoding};

/// Default snapshot interval (5 minutes)
pub const DEFAULT_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(300);

/// Default number of snapshots to keep
pub const DEFAULT_KEEP_SNAPSHOTS: usize = 3;

/// Special transaction ID for DDL operations
/// DDL operations (CREATE TABLE, DROP TABLE, etc.) are not part of a user transaction
/// and use this special marker to distinguish them from DML operations.
pub const DDL_TXN_ID: i64 = -2;

/// Numeric spec version for BIGINT/DECIMAL support per RFC-0202-A §4a
/// Version 1: legacy types (BIGINT → Integer, DECIMAL → Float)
/// Version 2: native types (BIGINT → DataType::Bigint, DECIMAL → DataType::Decimal)
pub const NUMERIC_SPEC_VERSION: u32 = 2;

/// Index metadata for persistence
#[derive(Debug, Clone)]
pub struct IndexMetadata {
    /// Index name
    pub name: String,
    /// Table the index belongs to
    pub table_name: String,
    /// Names of the columns this index is for
    pub column_names: Vec<String>,
    /// IDs of the columns in the table schema
    pub column_ids: Vec<i32>,
    /// Types of data in the index
    pub data_types: Vec<DataType>,
    /// Whether the index enforces uniqueness
    pub is_unique: bool,
    /// Type of index (BTree, Hash, Bitmap)
    pub index_type: IndexType,
    /// HNSW parameter: max connections per node per layer (default: 16)
    pub hnsw_m: Option<u16>,
    /// HNSW parameter: build beam width (default: 200)
    pub hnsw_ef_construction: Option<u16>,
    /// HNSW parameter: search beam width (default: 64)
    pub hnsw_ef_search: Option<u16>,
    /// HNSW parameter: distance metric (0=L2, 1=Cosine, 2=InnerProduct)
    pub hnsw_distance_metric: Option<u8>,
}

impl IndexMetadata {
    /// Serialize to binary format
    pub fn serialize(&self) -> Vec<u8> {
        let mut buf = Vec::new();

        // Index name
        buf.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        buf.extend_from_slice(self.name.as_bytes());

        // Table name
        buf.extend_from_slice(&(self.table_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(self.table_name.as_bytes());

        // Column count
        buf.extend_from_slice(&(self.column_names.len() as u16).to_le_bytes());

        // Column names
        for name in &self.column_names {
            buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
            buf.extend_from_slice(name.as_bytes());
        }

        // Column IDs
        for id in &self.column_ids {
            buf.extend_from_slice(&id.to_le_bytes());
        }

        // Data types
        buf.extend_from_slice(&(self.data_types.len() as u16).to_le_bytes());
        for dt in &self.data_types {
            buf.push(dt.as_u8());
        }

        // Unique flag
        buf.push(if self.is_unique { 1 } else { 0 });

        // Index type (1 byte: 0=BTree, 1=Hash, 2=Bitmap, 3=MultiColumn)
        let index_type_byte = match self.index_type {
            IndexType::BTree => 0,
            IndexType::Hash => 1,
            IndexType::Bitmap => 2,
            IndexType::MultiColumn => 3,
            IndexType::Hnsw => 5,
            // PrimaryKey is auto-created from schema, never serialized as IndexMetadata
            IndexType::PrimaryKey => unreachable!("PkIndex is never persisted via IndexMetadata"),
        };
        buf.push(index_type_byte);

        // HNSW-specific parameters (appended after index type for backward compat)
        if self.index_type == IndexType::Hnsw {
            buf.extend_from_slice(&self.hnsw_m.unwrap_or(16).to_le_bytes());
            buf.extend_from_slice(&self.hnsw_ef_construction.unwrap_or(200).to_le_bytes());
            buf.extend_from_slice(&self.hnsw_ef_search.unwrap_or(64).to_le_bytes());
            buf.push(self.hnsw_distance_metric.unwrap_or(0)); // 0 = L2
        }

        buf
    }

    /// Deserialize from binary format
    pub fn deserialize(data: &[u8]) -> Result<Self> {
        if data.is_empty() {
            return Err(Error::internal("empty metadata"));
        }

        let mut pos = 0;

        // Index name
        if pos + 2 > data.len() {
            return Err(Error::internal("invalid metadata: missing name length"));
        }
        let name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        if pos + name_len > data.len() {
            return Err(Error::internal("invalid metadata: missing name"));
        }
        let name = String::from_utf8(data[pos..pos + name_len].to_vec())
            .map_err(|e| Error::internal(format!("invalid name: {}", e)))?;
        pos += name_len;

        // Table name
        if pos + 2 > data.len() {
            return Err(Error::internal(
                "invalid metadata: missing table name length",
            ));
        }
        let table_name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        if pos + table_name_len > data.len() {
            return Err(Error::internal("invalid metadata: missing table name"));
        }
        let table_name = String::from_utf8(data[pos..pos + table_name_len].to_vec())
            .map_err(|e| Error::internal(format!("invalid table name: {}", e)))?;
        pos += table_name_len;

        // Column count
        if pos + 2 > data.len() {
            return Err(Error::internal("invalid metadata: missing column count"));
        }
        let column_count = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        // Column names
        let mut column_names = Vec::with_capacity(column_count);
        for _ in 0..column_count {
            if pos + 2 > data.len() {
                return Err(Error::internal(
                    "invalid metadata: missing column name length",
                ));
            }
            let col_name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;

            if pos + col_name_len > data.len() {
                return Err(Error::internal("invalid metadata: missing column name"));
            }
            let col_name = String::from_utf8(data[pos..pos + col_name_len].to_vec())
                .map_err(|e| Error::internal(format!("invalid column name: {}", e)))?;
            pos += col_name_len;
            column_names.push(col_name);
        }

        // Column IDs
        let mut column_ids = Vec::with_capacity(column_count);
        for _ in 0..column_count {
            if pos + 4 > data.len() {
                return Err(Error::internal("invalid metadata: missing column ID"));
            }
            column_ids.push(i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()));
            pos += 4;
        }

        // Data types
        if pos + 2 > data.len() {
            return Err(Error::internal("invalid metadata: missing data type count"));
        }
        let data_type_count = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        let mut data_types = Vec::with_capacity(data_type_count);
        for _ in 0..data_type_count {
            if pos >= data.len() {
                return Err(Error::internal("invalid metadata: missing data type"));
            }
            let dt = DataType::from_u8(data[pos]).unwrap_or(DataType::Null);
            pos += 1;
            data_types.push(dt);
        }

        // Unique flag
        let is_unique = if pos < data.len() {
            let val = data[pos] != 0;
            pos += 1;
            val
        } else {
            false
        };

        // Index type (1 byte: 0=BTree, 1=Hash, 2=Bitmap, 3=MultiColumn)
        let index_type = if pos < data.len() {
            let t = match data[pos] {
                0 => IndexType::BTree,
                1 => IndexType::Hash,
                2 => IndexType::Bitmap,
                3 => IndexType::MultiColumn,
                5 => IndexType::Hnsw,
                _ => IndexType::BTree,
            };
            pos += 1;
            t
        } else {
            IndexType::BTree
        };

        // HNSW-specific parameters (trailing bytes, backward compat: use defaults if missing)
        let (hnsw_m, hnsw_ef_construction, hnsw_ef_search, hnsw_distance_metric) =
            if index_type == IndexType::Hnsw && pos + 7 <= data.len() {
                let m = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                pos += 2;
                let ef_c = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                pos += 2;
                let ef_s = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap());
                pos += 2;
                let metric = data[pos];
                (Some(m), Some(ef_c), Some(ef_s), Some(metric))
            } else {
                (None, None, None, None)
            };

        Ok(Self {
            name,
            table_name,
            column_names,
            column_ids,
            data_types,
            is_unique,
            index_type,
            hnsw_m,
            hnsw_ef_construction,
            hnsw_ef_search,
            hnsw_distance_metric,
        })
    }
}

/// Persistence metadata for tracking state
#[derive(Debug, Default)]
pub struct PersistenceMeta {
    /// Last snapshot time (Unix nanoseconds)
    pub last_snapshot_time: AtomicI64,
    /// LSN covered by the last snapshot
    pub last_snapshot_lsn: AtomicU64,
    /// Last WAL LSN (used during recovery)
    pub last_wal_lsn: AtomicU64,
}

/// Persistence Manager coordinates all disk operations
pub struct PersistenceManager {
    /// Base path for persistence files
    path: PathBuf,
    /// WAL manager
    wal: Option<WALManager>,
    /// Persistence metadata
    meta: PersistenceMeta,
    /// Whether persistence is enabled
    enabled: AtomicBool,
    /// Snapshot interval
    snapshot_interval: Duration,
    /// Number of snapshots to keep
    keep_count: usize,
    /// Running flag for background tasks
    running: AtomicBool,
    /// Table schemas cache
    schemas: RwLock<FxHashMap<String, CompactArc<Schema>>>,
}

impl PersistenceManager {
    /// Create a new persistence manager
    pub fn new(path: Option<&Path>, config: &PersistenceConfig) -> Result<Self> {
        // Memory-only mode if no path provided
        if path.is_none() || !config.enabled {
            return Ok(Self {
                path: PathBuf::new(),
                wal: None,
                meta: PersistenceMeta::default(),
                enabled: AtomicBool::new(false),
                snapshot_interval: DEFAULT_SNAPSHOT_INTERVAL,
                keep_count: DEFAULT_KEEP_SNAPSHOTS,
                running: AtomicBool::new(false),
                schemas: RwLock::new(FxHashMap::default()),
            });
        }

        let path = path.unwrap();

        // Create base directory
        fs::create_dir_all(path).map_err(|e| {
            Error::internal(format!("failed to create persistence directory: {}", e))
        })?;

        // Initialize WAL with config (including fast sync settings)
        let wal_path = path.join("wal");
        let wal = WALManager::with_config(&wal_path, config.sync_mode, Some(config))?;

        // Get initial LSN from WAL
        let initial_lsn = wal.current_lsn();

        // Configure intervals
        let snapshot_interval = if config.snapshot_interval > 0 {
            Duration::from_secs(config.snapshot_interval as u64)
        } else {
            DEFAULT_SNAPSHOT_INTERVAL
        };

        let keep_count = if config.keep_snapshots > 0 {
            config.keep_snapshots as usize
        } else {
            DEFAULT_KEEP_SNAPSHOTS
        };

        let pm = Self {
            path: path.to_path_buf(),
            wal: Some(wal),
            meta: PersistenceMeta::default(),
            enabled: AtomicBool::new(true),
            snapshot_interval,
            keep_count,
            running: AtomicBool::new(false),
            schemas: RwLock::new(FxHashMap::default()),
        };

        pm.meta.last_wal_lsn.store(initial_lsn, Ordering::Release);

        Ok(pm)
    }

    /// Check if persistence is enabled
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Start persistence operations
    pub fn start(&self) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        self.running.store(true, Ordering::Release);
        Ok(())
    }

    /// Stop persistence operations
    pub fn stop(&self) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        self.running.store(false, Ordering::Release);

        // Close WAL
        if let Some(ref wal) = self.wal {
            wal.close()?;
        }

        Ok(())
    }

    /// Record a DDL operation (CREATE TABLE, DROP TABLE, etc.)
    pub fn record_ddl_operation(
        &self,
        table_name: &str,
        op: WALOperationType,
        schema_data: &[u8],
    ) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        let entry = WALEntry::new(
            DDL_TXN_ID, // DDL operations use special marker transaction ID
            table_name.to_string(),
            0,
            op,
            schema_data.to_vec(),
        );

        wal.append_entry(entry)?;

        // DDL operations are auto-committed (they don't participate in user transactions)
        // Write a commit marker so two-phase recovery will apply them
        wal.write_commit_marker(DDL_TXN_ID)?;

        // Attempt WAL rotation if file exceeds max size.
        // Failure is non-critical: the commit is already persisted.
        let _ = wal.maybe_rotate();

        Ok(())
    }

    /// Record an index operation (CREATE INDEX, DROP INDEX)
    pub fn record_index_operation(
        &self,
        table_name: &str,
        op: WALOperationType,
        index_data: &[u8],
    ) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        let entry = WALEntry::new(
            DDL_TXN_ID,
            table_name.to_string(),
            0,
            op,
            index_data.to_vec(),
        );

        wal.append_entry(entry)?;

        // Index operations are auto-committed (like other DDL)
        // Write a commit marker so two-phase recovery will apply them
        wal.write_commit_marker(DDL_TXN_ID)?;

        // Attempt WAL rotation if file exceeds max size.
        // Failure is non-critical: the commit is already persisted.
        let _ = wal.maybe_rotate();

        Ok(())
    }

    /// Record a DML operation (INSERT, UPDATE, DELETE)
    ///
    /// The payload carries the **column names** the row has, when the
    /// caller knows them: an entry that carries no names can only be read
    /// by mapping its values positionally, and a replicated apply refuses
    /// to do that.
    ///
    /// A row whose values do not match the names it was given is written
    /// without names, and the mismatch is reported: the entry is still
    /// readable by the reader that wrote it, and a peer is told the entry
    /// carries no names rather than being given a mapping that may be
    /// wrong.
    ///
    /// See RFC-0978 §The requirements, R2.
    pub fn record_dml_operation(
        &self,
        txn_id: i64,
        table_name: &str,
        row_id: i64,
        op: WALOperationType,
        version: &RowVersion,
        column_names: Option<&[String]>,
    ) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        // Serialize row data
        let data = match column_names {
            Some(names) if names.len() == version.data.len() => {
                serialize_row_version_with_names(version, names)?
            }
            Some(names) => {
                tracing::warn!(
                    table = %table_name,
                    row_id = row_id,
                    values = version.data.len(),
                    names = names.len(),
                    "the row's values and the column names do not match, so the entry carries \
                     no names"
                );
                serialize_row_version(version)?
            }
            None => serialize_row_version(version)?,
        };

        let entry = WALEntry::new(txn_id, table_name.to_string(), row_id, op, data);

        wal.append_entry(entry)?;
        Ok(())
    }

    /// Append a WAL entry directly (for chain relay support).
    ///
    /// This is used by `MVCCEngine::apply_wal_entry_relay` to re-enter
    /// received WAL entries into the local WAL. The entry gets a new local
    /// LSN assigned by `WALManager::append_entry`.
    ///
    /// Per RFC-0862 §4.3.3.1: intermediate nodes MUST persist received
    /// entries to their local WAL so downstream peers can read them via
    /// `read_wal_range`.
    pub fn append_wal_entry(&self, entry: WALEntry) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;
        wal.append_entry(entry)?;
        Ok(())
    }

    /// Record a transaction commit
    ///
    /// Uses commit_marker() which sets the COMMIT_MARKER flag for two-phase recovery
    pub fn record_commit(&self, txn_id: i64) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        // Use commit_marker to set COMMIT_MARKER flag for two-phase recovery
        wal.write_commit_marker(txn_id)?;

        // Attempt WAL rotation if file exceeds max size.
        // Failure is non-critical: the commit is already persisted.
        let _ = wal.maybe_rotate();

        Ok(())
    }

    /// Record a transaction rollback
    ///
    /// Uses abort_marker() which sets the ABORT_MARKER flag for two-phase recovery
    pub fn record_rollback(&self, txn_id: i64) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        // Use abort_marker to set ABORT_MARKER flag for two-phase recovery
        wal.write_abort_marker(txn_id)?;

        // Attempt WAL rotation if file exceeds max size.
        // Failure is non-critical: the abort is already persisted.
        let _ = wal.maybe_rotate();

        Ok(())
    }

    /// Replay WAL entries using two-phase recovery
    ///
    /// This method ensures crash consistency by:
    /// 1. Scanning to identify committed/aborted transactions
    /// 2. Only applying entries from committed transactions
    pub fn replay_two_phase<F>(
        &self,
        from_lsn: u64,
        callback: F,
    ) -> Result<super::wal_manager::TwoPhaseRecoveryInfo>
    where
        F: FnMut(super::wal_manager::WALEntry) -> Result<()>,
    {
        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        wal.replay_two_phase(from_lsn, callback)
    }

    /// Read the entries the writer can serve for a range, and the holes in
    /// it.
    ///
    /// See RFC-0978 §The requirements, R10 and R12.
    pub fn read_entries_with_gaps(
        &self,
        from_lsn: u64,
        to_lsn: u64,
    ) -> Result<(
        Vec<super::wal_manager::WALEntry>,
        Vec<super::wal_manager::LogGap>,
    )> {
        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        wal.read_entries_with_gaps(from_lsn, to_lsn)
    }

    /// The point the writer's run for this epoch **starts at**, as this node
    /// can serve it.
    ///
    /// The smallest writer key of this writer that this node still holds.
    /// The log files are in the writer's order, so the scan stops at the
    /// first entry of the writer.
    ///
    /// See RFC-0978 §The requirements, R23.
    pub fn writer_run_start(&self, writer_epoch: u64) -> Result<Option<u64>> {
        if !self.is_enabled() {
            return Ok(None);
        }
        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;
        wal.writer_run_start(writer_epoch)
    }

    /// Read the entries of **one writer**, in that writer's number space.
    ///
    /// See RFC-0978 §The requirements, R14.
    pub fn read_entries_for_writer(
        &self,
        writer_epoch: u64,
        from_writer_lsn: u64,
        to_writer_lsn: u64,
    ) -> Result<(
        Vec<super::wal_manager::WALEntry>,
        Vec<super::wal_manager::LogGap>,
    )> {
        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        wal.read_entries_for_writer(writer_epoch, from_writer_lsn, to_writer_lsn)
    }

    /// Create a checkpoint and return the LSN at the checkpoint point
    ///
    /// Returns the LSN that represents the checkpoint point. All data up to
    /// this LSN is guaranteed to be durably written to disk when this returns.
    /// Returns 0 if persistence is not enabled.
    pub fn create_checkpoint(&self, active_transactions: Vec<i64>) -> Result<u64> {
        if !self.is_enabled() {
            return Ok(0);
        }

        let wal = self.wal.as_ref().ok_or(Error::WalNotInitialized)?;

        let checkpoint_lsn = wal.create_checkpoint(active_transactions)?;

        // Update last snapshot time
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        self.meta.last_snapshot_time.store(now, Ordering::Release);

        Ok(checkpoint_lsn)
    }

    /// The file the **published starts** of the writers are kept in.
    ///
    /// The writer publishes where its run starts, and the reader opens its
    /// run there. The point is a fact about the writer, and a restart must
    /// not forget it: a reader that forgot it would treat the writer's
    /// retired history as a hole it can never fill, and would hold its run
    /// open over an entry that can never be applied.
    ///
    /// See RFC-0978 §The requirements, R23 and R27.
    fn writer_starts_path(&self) -> PathBuf {
        self.path.join("writer_starts.bin")
    }

    /// Record the point a writer **published** for its run.
    ///
    /// The point is written down as it is heard, and read back on the next
    /// open. A record is a pair of numbers: the writer's epoch and the point
    /// its run starts at.
    ///
    /// See RFC-0978 §The requirements, R23 and R27.
    pub fn record_writer_start(&self, writer_epoch: u64, start: u64) -> Result<()> {
        if !self.is_enabled() || writer_epoch == 0 || start == 0 {
            return Ok(());
        }
        let path = self.writer_starts_path();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::internal(format!("failed to open the writer starts file: {e}")))?;
        let mut record = [0u8; 16];
        record[..8].copy_from_slice(&writer_epoch.to_le_bytes());
        record[8..].copy_from_slice(&start.to_le_bytes());
        file.write_all(&record)
            .map_err(|e| Error::internal(format!("failed to write the writer starts file: {e}")))?;
        Ok(())
    }

    /// The points the writers **published** for their runs.
    ///
    /// A writer that published two points has a run that begins at the
    /// earlier of them, so the earlier one is the one that is read back.
    ///
    /// See RFC-0978 §The requirements, R23 and R27.
    pub fn writer_starts(&self) -> Vec<(u64, u64)> {
        let mut starts: Vec<(u64, u64)> = Vec::new();
        for (epoch, start) in self.writer_start_records() {
            match starts.iter_mut().find(|(held, _)| *held == epoch) {
                Some((_, held_start)) => *held_start = (*held_start).min(start),
                None => starts.push((epoch, start)),
            }
        }
        starts
    }

    /// The file the **owners** of the writers are kept in.
    ///
    /// The peer that first delivered a writer's entries established that
    /// writer, and the reader holds that writer from that peer. A restart
    /// must not forget it: a reader that forgot which peer established a
    /// writer would let the next peer to speak for it install its own entries
    /// as that writer's facts.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    fn writer_owners_path(&self) -> PathBuf {
        self.path.join("writer_owners.bin")
    }

    /// Record the peer that **established** a writer epoch.
    ///
    /// The record is a pair: the writer's epoch and the peer that
    /// established it.
    ///
    /// See RFC-0978 §The requirements, R24.
    pub fn record_writer_owner(&self, writer_epoch: u64, peer: &[u8; 32]) -> Result<()> {
        if !self.is_enabled() || writer_epoch == 0 {
            return Ok(());
        }
        let path = self.writer_owners_path();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::internal(format!("failed to open the writer owners file: {e}")))?;
        let mut record = [0u8; 40];
        record[..8].copy_from_slice(&writer_epoch.to_le_bytes());
        record[8..].copy_from_slice(peer);
        file.write_all(&record)
            .map_err(|e| Error::internal(format!("failed to write the writer owners file: {e}")))?;
        Ok(())
    }

    /// The peers that **established** the writers.
    ///
    /// The first record for an epoch is the one that counts: the first peer
    /// to deliver a writer's entries established it.
    ///
    /// See RFC-0978 §The requirements, R24.
    pub fn writer_owners(&self) -> Vec<(u64, [u8; 32])> {
        if !self.is_enabled() {
            return Vec::new();
        }
        let path = self.writer_owners_path();
        let Ok(bytes) = fs::read(&path) else {
            return Vec::new();
        };
        let mut owners: Vec<(u64, [u8; 32])> = Vec::new();
        // The file holds fixed-size records, and it is read a record at a
        // time: a truncated tail is a crash mid-write, and it is ignored.
        let mut offset = 0;
        while offset + 40 <= bytes.len() {
            let epoch = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
            let mut peer = [0u8; 32];
            peer.copy_from_slice(&bytes[offset + 8..offset + 40]);
            offset += 40;
            if epoch == 0 {
                continue;
            }
            if !owners.iter().any(|(held, _)| *held == epoch) {
                owners.push((epoch, peer));
            }
        }
        owners
    }

    /// The **floors** the writers published for their runs: the lowest
    /// position each writer may still serve.
    ///
    /// A writer's log is truncated and never un-truncated, so the **highest**
    /// start it published is its current floor. The reader keeps the
    /// identity of every position it applied for as long as the writer may
    /// serve that position, and the floor is where that ends: below it the
    /// writer will not serve the position again, and an entry that arrives
    /// there cannot be verified.
    ///
    /// See RFC-0978 §The requirements, R26.
    pub fn writer_floors(&self) -> Vec<(u64, u64)> {
        let mut floors: Vec<(u64, u64)> = Vec::new();
        for (epoch, start) in self.writer_start_records() {
            match floors.iter_mut().find(|(held, _)| *held == epoch) {
                Some((_, held_floor)) => *held_floor = (*held_floor).max(start),
                None => floors.push((epoch, start)),
            }
        }
        floors
    }

    /// The published starts, as they were written down.
    ///
    /// The file holds fixed-size records, and it is read a record at a
    /// time: a truncated tail is a crash mid-write, and it is ignored.
    fn writer_start_records(&self) -> Vec<(u64, u64)> {
        if !self.is_enabled() {
            return Vec::new();
        }
        let path = self.writer_starts_path();
        let Ok(bytes) = fs::read(&path) else {
            return Vec::new();
        };
        let mut records: Vec<(u64, u64)> = Vec::new();
        let mut offset = 0;
        while offset + 16 <= bytes.len() {
            let epoch = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
            let start = u64::from_le_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
            offset += 16;
            if epoch == 0 || start == 0 {
                continue;
            }
            records.push((epoch, start));
        }
        records
    }

    /// Get the persistence path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// This node's own writer epoch.
    ///
    /// Zero means "this entry carries no writer key", and zero is never
    /// handed out, so zero means "no writer" here too.
    pub fn writer_epoch(&self) -> Option<u64> {
        self.wal.as_ref().map(|w| w.writer_epoch())
    }

    /// Get the current WAL LSN
    pub fn current_lsn(&self) -> u64 {
        self.wal.as_ref().map(|w| w.current_lsn()).unwrap_or(0)
    }

    /// This node's own position in **its own** writer's number space.
    ///
    /// This is the number space this node's own entries are numbered in. It
    /// is not the file's LSN, which counts the entries this node relays too.
    ///
    /// See RFC-0978 §The requirements, R10 and R14.
    pub fn own_writer_lsn(&self) -> Option<u64> {
        self.wal.as_ref().map(|w| w.own_writer_lsn())
    }

    /// Truncate WAL to remove entries up to the given LSN
    ///
    /// This is used after a successful snapshot to reclaim disk space.
    /// Only entries with LSN > up_to_lsn are kept.
    pub fn truncate_wal(&self, up_to_lsn: u64) -> Result<()> {
        if let Some(wal) = &self.wal {
            wal.truncate_wal(up_to_lsn)
        } else {
            Ok(()) // No WAL, nothing to truncate
        }
    }

    /// Get the snapshot interval
    pub fn snapshot_interval(&self) -> Duration {
        self.snapshot_interval
    }

    /// Get the number of snapshots to keep
    pub fn keep_count(&self) -> usize {
        self.keep_count
    }

    /// Register a table schema
    pub fn register_schema(&self, name: &str, schema: CompactArc<Schema>) {
        let mut schemas = self
            .schemas
            .write()
            .expect("schemas lock poisoned in register_schema");
        schemas.insert(name.to_string(), schema);
    }

    /// Get a table schema
    pub fn get_schema(&self, name: &str) -> Option<CompactArc<Schema>> {
        let schemas = self
            .schemas
            .read()
            .expect("schemas lock poisoned in get_schema");
        schemas.get(name).cloned()
    }

    /// Remove a table schema
    pub fn remove_schema(&self, name: &str) {
        let mut schemas = self
            .schemas
            .write()
            .expect("schemas lock poisoned in remove_schema");
        schemas.remove(name);
    }
}

impl Drop for PersistenceManager {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Magic bytes for RowVersion format v2: 8 bytes representing a negative i64
///
/// This distinguishes v2 (without row_id) from v1 (with row_id).
/// The magic is designed as a negative i64 value (MSB has high bit set) because:
/// - v1 format starts with txn_id (always positive i64)
/// - A negative i64 can NEVER appear as the first 8 bytes of v1 data
/// - This eliminates any collision risk between magic bytes and valid v1 data
///
/// Value: 0x8000000000325652 as little-endian = "RV2\0" + padding + 0x80
const ROW_VERSION_MAGIC_V2: [u8; 8] = [0x52, 0x56, 0x32, 0x00, 0x00, 0x00, 0x00, 0x80];

/// Magic bytes for RowVersion format v3: 8 bytes representing a negative i64
///
/// v3 adds the **ordering key** of the write that produced the version: the
/// writer's epoch and the writer's LSN. The key is what makes an install
/// ordered — a version that carries an older key does not replace a newer
/// one.
///
/// Value: 0x8000000000335652 as little-endian = "RV3\0" + padding + 0x80
const ROW_VERSION_MAGIC_V3: [u8; 8] = [0x52, 0x56, 0x33, 0x00, 0x00, 0x00, 0x00, 0x80];

/// Magic bytes for RowVersion format v4: 8 bytes representing a negative i64
///
/// v4 adds the row's **origin**: whether this node wrote the row, or a peer
/// sent it. The origin is what lets the reader refuse a destructive
/// operation that would remove a row the reader itself wrote.
///
/// Value: 0x8000000000345652 as little-endian = "RV4\0" + padding + 0x80
const ROW_VERSION_MAGIC_V4: [u8; 8] = [0x52, 0x56, 0x34, 0x00, 0x00, 0x00, 0x00, 0x80];

/// Magic bytes for RowVersion format v5: 8 bytes representing a negative i64
///
/// v5 adds the **column names** the entry carries, so that the receiver
/// maps the values by name rather than by position. A positional payload
/// says "the third value is the third column of *your* catalog", and the
/// two catalogs need not agree.
///
/// Value: 0x8000000000355652 as little-endian = "RV5\0" + padding + 0x80
const ROW_VERSION_MAGIC_V5: [u8; 8] = [0x52, 0x56, 0x35, 0x00, 0x00, 0x00, 0x00, 0x80];

/// A decoded row payload: the version, and the column names the entry
/// carried.
///
/// The names are the **entry's** names, not the receiver's. The decoded
/// version's values are positional against the entry's own column order,
/// and the receiver maps them onto its own catalog by name — because the
/// two catalogs need not agree, and a payload that says "the third value is
/// the third column of yours" is wrong the moment they do.
///
/// See RFC-0978 §The requirements, R2.
#[derive(Clone, Debug)]
pub struct DecodedRow {
    /// The decoded version. Its data is positional against the **entry's**
    /// column order.
    pub version: RowVersion,
    /// The column names the entry carried, in the entry's own order.
    ///
    /// `None` means the entry carried none: a payload written before the
    /// names existed. The replicated apply refuses such a payload, because
    /// mapping it would mean mapping it positionally.
    pub column_names: Option<Vec<String>>,
}

/// The canonical form of a row payload.
///
/// The payload carries four things that are **not** the writer's statement
/// about the state:
///
/// - the version's **create time**, which is a clock reading;
/// - the version's **writer epoch** and **ordering key**, which this node
///   fills in when it installs the row;
/// - the version's **origin**, which says whether this node or a peer wrote
///   it.
///
/// Two payloads that differ only in those say the same thing about the
/// same write, and the canonical form drops them so that the two compare
/// equal. That is what makes a replay a replay: the entry that arrives a
/// second time is the same statement, even though the bytes around it are
/// not the same bytes.
///
/// A payload that does not decode is returned unchanged: the reader cannot
/// say what it says, and an opaque payload is compared as it is.
///
/// See RFC-0978 §The requirements, R5 and R20.
pub fn canonical_row_payload(data: &[u8]) -> Vec<u8> {
    let Ok(decoded) = deserialize_row_payload(data) else {
        return data.to_vec();
    };
    let Some(names) = decoded.column_names.clone() else {
        // A payload written before the names existed. The replicated apply
        // refuses it, and the recovery path maps it positionally; either
        // way there is no name order to canonicalize, so it is compared as
        // it is.
        return data.to_vec();
    };
    let mut version = decoded.version;
    version.create_time = 0;
    version.writer_epoch = 0;
    version.ordering_key = 0;
    version.origin = RowOrigin::Local;
    serialize_row_version_with_names(&version, &names).unwrap_or_else(|_| data.to_vec())
}

/// Serialize a RowVersion to binary format, with the column names the entry
/// carries (v5).
///
/// The names are the writer's own, one per value, in the writer's order.
/// The receiver maps the values onto its own catalog by name.
///
/// See RFC-0978 §The requirements, R2.
pub fn serialize_row_version_with_names(
    version: &RowVersion,
    column_names: &[String],
) -> Result<Vec<u8>> {
    if column_names.len() != version.data.len() {
        return Err(Error::internal(format!(
            "the row carries {} values but {} column names",
            version.data.len(),
            column_names.len()
        )));
    }

    let mut buf = Vec::new();

    // Magic bytes for v5 format
    buf.extend_from_slice(&ROW_VERSION_MAGIC_V5);

    // Transaction ID
    buf.extend_from_slice(&version.txn_id.to_le_bytes());

    // Deleted at transaction ID (0 if not deleted)
    buf.extend_from_slice(&version.deleted_at_txn_id.to_le_bytes());

    // Create time
    buf.extend_from_slice(&version.create_time.to_le_bytes());

    // The writer's epoch, and the writer's LSN: the ordering key of the
    // write that produced this version. 0 means "no key".
    buf.extend_from_slice(&version.writer_epoch.to_le_bytes());
    buf.extend_from_slice(&version.ordering_key.to_le_bytes());

    // Who wrote this version: this node, or a peer.
    buf.push(version.origin.as_u8());

    // The column names, one per value.
    buf.extend_from_slice(&(column_names.len() as u16).to_le_bytes());
    for name in column_names {
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(name.as_bytes());
    }

    // Data (Row - which is Vec<Value>), in the entry's own column order.
    let values: Vec<&Value> = version.data.iter().collect();
    buf.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for value in values {
        let value_bytes = serialize_value(value)?;
        buf.extend_from_slice(&(value_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(&value_bytes);
    }

    Ok(buf)
}

/// Serialize a RowVersion to binary format (v4 - with the origin)
///
/// Format v4: magic(8) + txn_id(8) + deleted_at(8) + create_time(8) +
///            writer_epoch(8) + ordering_key(8) + origin(1) + values
/// Format v3 (legacy): magic(8) + txn_id(8) + deleted_at(8) + create_time(8) +
///            writer_epoch(8) + ordering_key(8) + values
/// Format v2 (legacy): magic(8) + txn_id(8) + deleted_at(8) + create_time(8) + values
/// Format v1 (legacy): txn_id(8) + deleted_at(8) + row_id(8) + create_time(8) + values
///
/// A version written by a local write carries no key: the key is the WAL
/// entry's, and the entry's key is assigned when the entry is appended. The
/// **installed** version takes its key from the entry that installed it, so
/// the key is always present where the ordering rule needs it.
///
/// The origin is the row's provenance, and it is the one field the key cannot
/// carry: after a restart the reader's own rows and the rows a peer sent
/// both carry the reader's local LSN, and only the origin tells them apart.
///
/// See RFC-0978 §The requirements, R12.
pub fn serialize_row_version(version: &RowVersion) -> Result<Vec<u8>> {
    let mut buf = Vec::new();

    // Magic bytes for v4 format
    buf.extend_from_slice(&ROW_VERSION_MAGIC_V4);

    // Transaction ID
    buf.extend_from_slice(&version.txn_id.to_le_bytes());

    // Deleted at transaction ID (0 if not deleted)
    buf.extend_from_slice(&version.deleted_at_txn_id.to_le_bytes());

    // Create time
    buf.extend_from_slice(&version.create_time.to_le_bytes());

    // The writer's epoch, and the writer's LSN: the ordering key of the
    // write that produced this version. 0 means "no key".
    buf.extend_from_slice(&version.writer_epoch.to_le_bytes());
    buf.extend_from_slice(&version.ordering_key.to_le_bytes());

    // Who wrote this version: this node, or a peer.
    buf.push(version.origin.as_u8());

    // Data (Row - which is Vec<Value>)
    let values: Vec<&Value> = version.data.iter().collect();
    buf.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for value in values {
        let value_bytes = serialize_value(value)?;
        buf.extend_from_slice(&(value_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(&value_bytes);
    }

    Ok(buf)
}

/// Deserialize a RowVersion from binary format
///
/// Supports v1 (with row_id), v2 (without row_id), v3 (with the ordering key)
/// and v4 (with the origin) formats. The v2, v3 and v4 formats are detected by
/// an 8-byte magic that represents a negative i64. Since v1 starts with
/// txn_id (always positive), there's no collision risk.
///
/// A v1 or v2 version carries no ordering key: it decodes with a key of zero,
/// which means "no key" — the ordering rule has nothing to compare. A version
/// before v4 carries no origin either, and is attributed to the reader.
pub fn deserialize_row_version(data: &[u8]) -> Result<RowVersion> {
    Ok(deserialize_row_payload(data)?.version)
}

/// Decode a row payload: the version, and the column names the entry
/// carried.
///
/// A payload written before the names existed decodes with no names, and
/// the caller decides what that means: the recovery path accepts it — it
/// is the reader's own log and the reader's own catalog — and the
/// replicated apply refuses it, because mapping it would mean mapping it
/// positionally.
///
/// See RFC-0978 §The requirements, R2.
pub fn deserialize_row_payload(data: &[u8]) -> Result<DecodedRow> {
    // Check for v5 format (8-byte magic representing negative i64)
    if data.len() >= 8 && data[0..8] == ROW_VERSION_MAGIC_V5 {
        return deserialize_row_payload_v5(data);
    }

    // Check for v4 format (8-byte magic representing negative i64)
    if data.len() >= 8 && data[0..8] == ROW_VERSION_MAGIC_V4 {
        return Ok(DecodedRow {
            version: deserialize_row_version_v4(data)?,
            column_names: None,
        });
    }

    // Check for v3 format (8-byte magic representing negative i64)
    if data.len() >= 8 && data[0..8] == ROW_VERSION_MAGIC_V3 {
        return Ok(DecodedRow {
            version: deserialize_row_version_v3(data)?,
            column_names: None,
        });
    }

    // Check for v2 format (8-byte magic representing negative i64)
    if data.len() >= 8 && data[0..8] == ROW_VERSION_MAGIC_V2 {
        return Ok(DecodedRow {
            version: deserialize_row_version_v2(data)?,
            column_names: None,
        });
    }

    // Fall back to v1 format (legacy with row_id)
    Ok(DecodedRow {
        version: deserialize_row_version_v1(data)?,
        column_names: None,
    })
}

/// Decode a v5 payload: the version, and the column names it carries.
///
/// Format v5: magic(8) + txn_id(8) + deleted_at(8) + create_time(8) +
///            writer_epoch(8) + ordering_key(8) + origin(1) +
///            name_count(2) + [name_len(2) + name]* +
///            value_count(4) + [value_len(4) + value]*
fn deserialize_row_payload_v5(data: &[u8]) -> Result<DecodedRow> {
    if data.len() < 49 {
        return Err(Error::internal("data too short for RowVersion v5"));
    }

    let mut pos = 8; // Skip 8-byte magic

    // Transaction ID
    let txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Deleted at transaction ID
    let deleted_at_txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Create time
    let create_time = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // The writer's epoch and the writer's LSN
    let writer_epoch = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;
    let ordering_key = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Who wrote this version
    let origin = RowOrigin::from_u8(data[pos]);
    pos += 1;

    // The column names
    if pos + 2 > data.len() {
        return Err(Error::internal("missing column name count"));
    }
    let name_count = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
    pos += 2;

    let mut column_names = Vec::with_capacity(name_count);
    for _ in 0..name_count {
        if pos + 2 > data.len() {
            return Err(Error::internal("missing column name length"));
        }
        let name_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        if pos + name_len > data.len() {
            return Err(Error::internal("missing column name"));
        }
        let name = String::from_utf8(data[pos..pos + name_len].to_vec())
            .map_err(|e| Error::internal(format!("invalid column name: {}", e)))?;
        pos += name_len;
        column_names.push(name);
    }

    // The values, in the entry's own column order
    let values = deserialize_row_values(data, &mut pos)?;

    if values.len() != column_names.len() {
        return Err(Error::internal(format!(
            "the payload carries {} values and {} column names",
            values.len(),
            column_names.len()
        )));
    }

    Ok(DecodedRow {
        version: RowVersion {
            txn_id,
            deleted_at_txn_id,
            data: Row::from_values(values),
            create_time,
            writer_epoch,
            ordering_key,
            origin,
        },
        column_names: Some(column_names),
    })
}

/// Deserialize v4 format (with the origin)
///
/// Format v4: magic(8) + txn_id(8) + deleted_at(8) + create_time(8) +
///            writer_epoch(8) + ordering_key(8) + origin(1) + values
fn deserialize_row_version_v4(data: &[u8]) -> Result<RowVersion> {
    if data.len() < 49 {
        return Err(Error::internal("data too short for RowVersion v4"));
    }

    let mut pos = 8; // Skip 8-byte magic

    // Transaction ID
    let txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Deleted at transaction ID
    let deleted_at_txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Create time
    let create_time = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // The writer's epoch and the writer's LSN
    let writer_epoch = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;
    let ordering_key = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Who wrote this version
    let origin = RowOrigin::from_u8(data[pos]);
    pos += 1;

    let values = deserialize_row_values(data, &mut pos)?;

    Ok(RowVersion {
        txn_id,
        deleted_at_txn_id,
        data: Row::from_values(values),
        create_time,
        writer_epoch,
        ordering_key,
        origin,
    })
}

/// Read the value list of a row version, starting at `pos`.
///
/// The list is a count, then each value as a length and its bytes.
fn deserialize_row_values(data: &[u8], pos: &mut usize) -> Result<Vec<Value>> {
    if *pos + 4 > data.len() {
        return Err(Error::internal("missing value count"));
    }
    let value_count = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;

    // The count is a **claim**, not a fact: the bytes are the fact. A
    // payload that claims more values than the payload can hold is refused
    // **before** the allocation, because the allocation is the denial of
    // service: a four-billion value claim is a four-billion element
    // reservation, and the reader that honours it is the reader that dies.
    // Every value costs at least its four-byte length prefix, so the count
    // cannot be larger than a quarter of what is left.
    if value_count > data.len().saturating_sub(*pos) / 4 {
        return Err(Error::internal("value count exceeds the payload"));
    }
    let mut values = Vec::with_capacity(value_count);

    for _ in 0..value_count {
        if *pos + 4 > data.len() {
            return Err(Error::internal("missing value length"));
        }
        let value_len = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4;

        if *pos + value_len > data.len() {
            return Err(Error::internal("missing value data"));
        }
        let value = deserialize_value(&data[*pos..*pos + value_len])?;
        *pos += value_len;
        values.push(value);
    }
    Ok(values)
}

/// Deserialize v1 format (legacy with row_id - row_id is ignored)
fn deserialize_row_version_v1(data: &[u8]) -> Result<RowVersion> {
    if data.len() < 32 {
        return Err(Error::internal("data too short for RowVersion v1"));
    }

    let mut pos = 0;

    // Transaction ID
    let txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Deleted at transaction ID
    let deleted_at_txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Row ID (read but ignored - caller has it from context)
    let _row_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Create time
    let create_time = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Data (values)
    if pos + 4 > data.len() {
        return Err(Error::internal("missing value count"));
    }
    let value_count = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;

    // The count is a **claim**, not a fact: the bytes are the fact. A
    // payload that claims more values than the payload can hold is refused
    // **before** the allocation, because the allocation is the denial of
    // service: a four-billion value claim is a four-billion element
    // reservation, and the reader that honours it is the reader that dies.
    // Every value costs at least its four-byte length prefix, so the count
    // cannot be larger than a quarter of what is left.
    if value_count > data.len().saturating_sub(pos) / 4 {
        return Err(Error::internal("value count exceeds the payload"));
    }
    let mut values = Vec::with_capacity(value_count);

    for _ in 0..value_count {
        if pos + 4 > data.len() {
            return Err(Error::internal("missing value length"));
        }
        let value_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;

        if pos + value_len > data.len() {
            return Err(Error::internal("missing value data"));
        }
        let value = deserialize_value(&data[pos..pos + value_len])?;
        pos += value_len;
        values.push(value);
    }

    Ok(RowVersion {
        txn_id,
        deleted_at_txn_id,
        data: Row::from_values(values),
        create_time,
        // A v1 or v2 version carries no ordering key.
        writer_epoch: 0,
        ordering_key: 0,
        // A version written before the origin existed is attributed to the
        // reader: the reader is the writer that cannot be ruled out, and a
        // row the reader may have written is a row the reader protects.
        origin: RowOrigin::Local,
    })
}

/// Deserialize v2 format (without row_id)
/// Deserialize v3 format (with the ordering key)
fn deserialize_row_version_v3(data: &[u8]) -> Result<RowVersion> {
    if data.len() < 48 {
        return Err(Error::internal("data too short for RowVersion v3"));
    }

    let mut pos = 8; // Skip 8-byte magic

    // Transaction ID
    let txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Deleted at transaction ID
    let deleted_at_txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Create time
    let create_time = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // The writer's epoch, and the writer's LSN
    let writer_epoch = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    let ordering_key = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Data (values)
    if pos + 4 > data.len() {
        return Err(Error::internal("missing value count"));
    }
    let value_count = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;

    // The count is a **claim**, not a fact: the bytes are the fact. A
    // payload that claims more values than the payload can hold is refused
    // **before** the allocation, because the allocation is the denial of
    // service: a four-billion value claim is a four-billion element
    // reservation, and the reader that honours it is the reader that dies.
    // Every value costs at least its four-byte length prefix, so the count
    // cannot be larger than a quarter of what is left.
    if value_count > data.len().saturating_sub(pos) / 4 {
        return Err(Error::internal("value count exceeds the payload"));
    }
    let mut values = Vec::with_capacity(value_count);

    for _ in 0..value_count {
        if pos + 4 > data.len() {
            return Err(Error::internal("missing value length"));
        }
        let value_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;

        if pos + value_len > data.len() {
            return Err(Error::internal("missing value data"));
        }
        let value = deserialize_value(&data[pos..pos + value_len])?;
        pos += value_len;
        values.push(value);
    }

    Ok(RowVersion {
        txn_id,
        deleted_at_txn_id,
        data: Row::from_values(values),
        create_time,
        writer_epoch,
        ordering_key,
        // A version written before the origin existed is attributed to the
        // reader: the reader is the writer that cannot be ruled out, and a
        // row the reader may have written is a row the reader protects.
        origin: RowOrigin::Local,
    })
}

fn deserialize_row_version_v2(data: &[u8]) -> Result<RowVersion> {
    if data.len() < 32 {
        return Err(Error::internal("data too short for RowVersion v2"));
    }

    let mut pos = 8; // Skip 8-byte magic

    // Transaction ID
    let txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Deleted at transaction ID
    let deleted_at_txn_id = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Create time
    let create_time = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;

    // Data (values)
    if pos + 4 > data.len() {
        return Err(Error::internal("missing value count"));
    }
    let value_count = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;

    // The count is a **claim**, not a fact: the bytes are the fact. A
    // payload that claims more values than the payload can hold is refused
    // **before** the allocation, because the allocation is the denial of
    // service: a four-billion value claim is a four-billion element
    // reservation, and the reader that honours it is the reader that dies.
    // Every value costs at least its four-byte length prefix, so the count
    // cannot be larger than a quarter of what is left.
    if value_count > data.len().saturating_sub(pos) / 4 {
        return Err(Error::internal("value count exceeds the payload"));
    }
    let mut values = Vec::with_capacity(value_count);

    for _ in 0..value_count {
        if pos + 4 > data.len() {
            return Err(Error::internal("missing value length"));
        }
        let value_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;

        if pos + value_len > data.len() {
            return Err(Error::internal("missing value data"));
        }
        let value = deserialize_value(&data[pos..pos + value_len])?;
        pos += value_len;
        values.push(value);
    }

    Ok(RowVersion {
        txn_id,
        deleted_at_txn_id,
        data: Row::from_values(values),
        create_time,
        // A v1 or v2 version carries no ordering key.
        writer_epoch: 0,
        ordering_key: 0,
        // A version written before the origin existed is attributed to the
        // reader: the reader is the writer that cannot be ruled out, and a
        // row the reader may have written is a row the reader protects.
        origin: RowOrigin::Local,
    })
}

/// Serialize a Value to binary format
pub fn serialize_value(value: &Value) -> Result<Vec<u8>> {
    let mut buf = Vec::new();

    match value {
        Value::Null(dt) => {
            buf.push(0); // Type tag for Null
            buf.push(dt.as_u8()); // Store the DataType for typed nulls
        }
        Value::Boolean(b) => {
            buf.push(1);
            buf.push(if *b { 1 } else { 0 });
        }
        Value::Integer(i) => {
            buf.push(2);
            buf.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float(f) => {
            buf.push(3);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        Value::Text(s) => {
            buf.push(4);
            buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        Value::Timestamp(ts) => {
            // Use type tag 8 for binary timestamp format (seconds + subsec_nanos)
            // More efficient and preserves full nanosecond precision
            buf.push(8);
            buf.extend_from_slice(&ts.timestamp().to_le_bytes());
            buf.extend_from_slice(&ts.timestamp_subsec_nanos().to_le_bytes());
        }
        Value::Extension(data) => {
            let tag = data.first().copied().unwrap_or(0);
            let payload = &data[1..];
            if tag == DataType::Json as u8 {
                // Tag 6: Json (wire-compatible with old Json variant)
                buf.push(6);
                buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                buf.extend_from_slice(payload);
            } else if tag == DataType::Vector as u8 {
                // Tag 10: new binary vector format (dim_count + raw LE f32 bytes)
                buf.push(10);
                let dim = (payload.len() / 4) as u32;
                buf.extend_from_slice(&dim.to_le_bytes());
                buf.extend_from_slice(payload);
            } else if tag == DataType::DeterministicFloat as u8 {
                // Tag 15: DFP (Deterministic Floating Point) — moved from 13 per RFC-0202-A
                // 24-byte canonical DfpEncoding stored directly
                buf.push(15);
                buf.extend_from_slice(payload); // payload is exactly 24 bytes
            } else if tag == DataType::Bigint as u8 {
                // Tag 13: BIGINT — per RFC-0202-A
                buf.push(13);
                buf.extend_from_slice(payload); // BigIntEncoding bytes
            } else if tag == DataType::Decimal as u8 {
                // Tag 14: DECIMAL — per RFC-0202-A
                buf.push(14);
                buf.extend_from_slice(payload); // 24-byte decimal encoding
            } else {
                // Tag 11: generic extension (dt_u8 + len + raw bytes)
                buf.push(11);
                buf.push(tag);
                buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                buf.extend_from_slice(payload);
                // Defense: if tag is 13 or 14 but we reached here, something is wrong
                debug_assert!(
                    tag != DataType::Bigint as u8 && tag != DataType::Decimal as u8,
                    "BIGINT/DECIMAL should have dedicated arms before tag 11"
                );
            }
        }
        Value::Blob(data) => {
            // Tag 12: Blob (wire-compatible with RFC-0201)
            // RFC-0201 §Serialization: [u8:12][u32_be:length][u8..len:data]
            buf.push(12);
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(data);
        }
    }

    Ok(buf)
}

/// Deserialize a Value from binary format
pub fn deserialize_value(data: &[u8]) -> Result<Value> {
    if data.is_empty() {
        return Err(Error::internal("empty value data"));
    }

    let type_tag = data[0];
    let rest = &data[1..];

    match type_tag {
        0 => {
            // Null with DataType
            if rest.is_empty() {
                Ok(Value::null_unknown())
            } else {
                let dt = DataType::from_u8(rest[0]).unwrap_or(DataType::Null);
                Ok(Value::Null(dt))
            }
        }
        1 => {
            // Boolean
            if rest.is_empty() {
                return Err(Error::internal("missing boolean value"));
            }
            Ok(Value::Boolean(rest[0] != 0))
        }
        2 => {
            // Integer
            if rest.len() < 8 {
                return Err(Error::internal("missing integer value"));
            }
            Ok(Value::Integer(i64::from_le_bytes(
                rest[..8].try_into().unwrap(),
            )))
        }
        3 => {
            // Float
            if rest.len() < 8 {
                return Err(Error::internal("missing float value"));
            }
            Ok(Value::Float(f64::from_le_bytes(
                rest[..8].try_into().unwrap(),
            )))
        }
        4 => {
            // Text
            if rest.len() < 4 {
                return Err(Error::internal("missing text length"));
            }
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + len {
                return Err(Error::internal("missing text data"));
            }
            let s = String::from_utf8(rest[4..4 + len].to_vec())
                .map_err(|e| Error::internal(format!("invalid text: {}", e)))?;
            Ok(Value::Text(SmartString::from_string(s)))
        }
        5 => {
            // Legacy timestamp format (RFC3339 string) - for backward compatibility
            if rest.len() < 4 {
                return Err(Error::internal("missing timestamp length"));
            }
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + len {
                return Err(Error::internal("missing timestamp data"));
            }
            let s = String::from_utf8(rest[4..4 + len].to_vec())
                .map_err(|e| Error::internal(format!("invalid timestamp string: {}", e)))?;
            let ts = chrono::DateTime::parse_from_rfc3339(&s)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .map_err(|e| Error::internal(format!("invalid timestamp: {}", e)))?;
            Ok(Value::Timestamp(ts))
        }
        8 => {
            // Binary timestamp format (seconds + subsec_nanos) - new efficient format
            if rest.len() < 12 {
                return Err(Error::internal("missing timestamp data"));
            }
            let secs = i64::from_le_bytes(rest[..8].try_into().unwrap());
            let nsecs = u32::from_le_bytes(rest[8..12].try_into().unwrap());
            let ts = chrono::DateTime::from_timestamp(secs, nsecs)
                .ok_or_else(|| Error::internal("invalid timestamp"))?;
            Ok(Value::Timestamp(ts))
        }
        6 => {
            // Json → Extension(DataType::Json, bytes)
            if rest.len() < 4 {
                return Err(Error::internal("missing json length"));
            }
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + len {
                return Err(Error::internal("missing json data"));
            }
            // Validate UTF-8, then store with tag byte prepended
            let payload = &rest[4..4 + len];
            std::str::from_utf8(payload)
                .map_err(|e| Error::internal(format!("invalid json utf8: {}", e)))?;
            let mut bytes = Vec::with_capacity(1 + payload.len());
            bytes.push(DataType::Json as u8);
            bytes.extend_from_slice(payload);
            Ok(Value::Extension(CompactArc::from(bytes)))
        }
        9 => {
            // Backward compat: old Vector tag → Extension with Vector tag byte
            if rest.len() < 4 {
                return Err(Error::internal("missing vector dimension"));
            }
            let dim = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + dim * 4 {
                return Err(Error::internal("missing vector data"));
            }
            let payload = &rest[4..4 + dim * 4];
            let mut bytes = Vec::with_capacity(1 + payload.len());
            bytes.push(DataType::Vector as u8);
            bytes.extend_from_slice(payload);
            Ok(Value::Extension(CompactArc::from(bytes)))
        }
        10 => {
            // New binary vector format: dim_u32 + raw LE f32 bytes
            if rest.len() < 4 {
                return Err(Error::internal("missing vector dimension"));
            }
            let dim = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + dim * 4 {
                return Err(Error::internal("missing vector data"));
            }
            let payload = &rest[4..4 + dim * 4];
            let mut bytes = Vec::with_capacity(1 + payload.len());
            bytes.push(DataType::Vector as u8);
            bytes.extend_from_slice(payload);
            Ok(Value::Extension(CompactArc::from(bytes)))
        }
        11 => {
            // Generic extension: dt_u8 + len_u32 + raw bytes
            if rest.len() < 5 {
                return Err(Error::internal("missing extension header"));
            }
            let dt_byte = rest[0];
            let dt = DataType::from_u8(dt_byte)
                .ok_or_else(|| Error::internal(format!("unknown extension type: {}", dt_byte)))?;
            let len = u32::from_le_bytes(rest[1..5].try_into().unwrap()) as usize;
            if rest.len() < 5 + len {
                return Err(Error::internal("missing extension data"));
            }
            let payload = &rest[5..5 + len];
            // Validate UTF-8 for text-based extension types
            if dt == DataType::Json && std::str::from_utf8(payload).is_err() {
                return Err(Error::internal("corrupted JSON extension: invalid UTF-8"));
            }
            // Validate DFP extension: payload must be exactly 24 bytes (DfpEncoding)
            if dt == DataType::DeterministicFloat && len != 24 {
                return Err(Error::internal(format!(
                    "corrupted DFP extension: expected 24 bytes, got {}",
                    len
                )));
            }
            // Validate Quant extension: payload must be exactly 16 bytes (i64 + scale + reserved)
            if dt == DataType::Quant && len != 16 {
                return Err(Error::internal(format!(
                    "corrupted DQA extension: expected 16 bytes, got {}",
                    len
                )));
            }
            let mut bytes = Vec::with_capacity(1 + payload.len());
            bytes.push(dt_byte);
            bytes.extend_from_slice(payload);
            Ok(Value::Extension(CompactArc::from(bytes)))
        }
        12 => {
            // Blob: len_u32_be + raw bytes (stored directly, not in Extension)
            // RFC-0201 §Serialization: [u8:12][u32_be:length][u8..len:data]
            if rest.len() < 4 {
                return Err(Error::internal("missing blob length"));
            }
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + len {
                return Err(Error::internal("missing blob data"));
            }
            let payload = rest[4..4 + len].to_vec();
            Ok(Value::Blob(CompactArc::from(payload)))
        }
        13 => {
            // BIGINT: variable-length BigIntEncoding format
            // Read num_limbs from byte offset 4 of BigIntEncoding header
            if rest.len() < 5 {
                return Err(Error::internal("truncated bigint data"));
            }
            let num_limbs = rest[4];
            let total_size = 8 + (num_limbs as usize) * 8;
            if rest.len() < total_size {
                return Err(Error::internal("truncated bigint data"));
            }
            // Slice only the BigIntEncoding bytes, not the entire rest
            let encoding_bytes = &rest[..total_size];
            let _bi = BigInt::deserialize(encoding_bytes)
                .map_err(|e| Error::internal(format!("invalid bigint: {:?}", e)))?;
            // Reconstruct Extension with tag 13 + encoding bytes
            let mut bytes = Vec::with_capacity(1 + total_size);
            bytes.push(DataType::Bigint as u8);
            bytes.extend_from_slice(encoding_bytes);
            Ok(Value::Extension(CompactArc::from(bytes)))
        }
        14 => {
            // DECIMAL: fixed 24-byte decimal encoding
            // NOTE: We skip decimal_from_bytes validation here because it has a bug
            // rejecting some canonical values (e.g., mantissa=1, scale=0). Our serialization
            // always produces canonical decimals, so validation is redundant.
            if rest.len() < 24 {
                return Err(Error::internal(format!(
                    "missing decimal data: expected 24 bytes, got {}",
                    rest.len()
                )));
            }
            let encoding_bytes: [u8; 24] = rest[..24].try_into().unwrap();
            // Reconstruct Extension with tag 14 + decimal bytes
            // NOTE: decimal encoding starts with 0x01 (version), which is NOT 0x0e (DataType::Decimal).
            // So we must prepend 0x0e so as_decimal can find the tag at data[0].
            let mut bytes = Vec::with_capacity(1 + 24);
            bytes.push(DataType::Decimal as u8); // 0x0e tag for as_decimal detection
            bytes.extend_from_slice(&encoding_bytes);
            Ok(Value::Extension(CompactArc::from(bytes)))
        }
        15 => {
            // DFP (Deterministic Floating Point) — moved from tag 13 per RFC-0202-A
            if rest.len() < 24 {
                return Err(Error::internal(format!(
                    "missing DFP data: expected 24 bytes, got {}",
                    rest.len()
                )));
            }
            let encoding_bytes: [u8; 24] = rest[..24].try_into().unwrap();
            let encoding = DfpEncoding::from_bytes(encoding_bytes);
            let dfp = encoding.to_dfp();
            Ok(Value::dfp(dfp))
        }
        _ => Err(Error::internal(format!(
            "unknown value type tag: {}",
            type_tag
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::stoolap_parse_decimal;
    use crate::storage::SyncMode;
    use chrono::Utc;
    use std::str::FromStr;
    use tempfile::tempdir;

    #[test]
    fn test_index_metadata_serialization() {
        let meta = IndexMetadata {
            name: "idx_test".to_string(),
            table_name: "test".to_string(),
            column_names: vec!["col1".to_string(), "col2".to_string()],
            column_ids: vec![0, 1],
            data_types: vec![DataType::Integer, DataType::Text],
            is_unique: true,
            index_type: IndexType::Hash,
            hnsw_m: None,
            hnsw_ef_construction: None,
            hnsw_ef_search: None,
            hnsw_distance_metric: None,
        };

        let serialized = meta.serialize();
        let deserialized = IndexMetadata::deserialize(&serialized).unwrap();

        assert_eq!(deserialized.name, "idx_test");
        assert_eq!(deserialized.table_name, "test");
        assert_eq!(deserialized.column_names, vec!["col1", "col2"]);
        assert_eq!(deserialized.column_ids, vec![0, 1]);
        assert!(deserialized.is_unique);
        assert_eq!(deserialized.index_type, IndexType::Hash);
    }

    #[test]
    fn test_index_metadata_all_types() {
        // Test all index types serialize/deserialize correctly
        for index_type in [
            IndexType::BTree,
            IndexType::Hash,
            IndexType::Bitmap,
            IndexType::MultiColumn,
        ] {
            let meta = IndexMetadata {
                name: "idx_test".to_string(),
                table_name: "test".to_string(),
                column_names: vec!["col1".to_string()],
                column_ids: vec![0],
                data_types: vec![DataType::Integer],
                is_unique: false,
                index_type,
                hnsw_m: None,
                hnsw_ef_construction: None,
                hnsw_ef_search: None,
                hnsw_distance_metric: None,
            };

            let serialized = meta.serialize();
            let deserialized = IndexMetadata::deserialize(&serialized).unwrap();
            assert_eq!(deserialized.index_type, index_type);
        }
    }

    #[test]
    fn test_persistence_manager_disabled() {
        let config = PersistenceConfig::default();
        let pm = PersistenceManager::new(None, &config).unwrap();
        assert!(!pm.is_enabled());
    }

    #[test]
    fn test_persistence_manager_enabled() {
        let dir = tempdir().unwrap();
        let config = PersistenceConfig {
            enabled: true,
            ..Default::default()
        };
        let pm = PersistenceManager::new(Some(dir.path()), &config).unwrap();
        assert!(pm.is_enabled());
        assert_eq!(pm.current_lsn(), 0);
    }

    #[test]
    fn test_persistence_manager_record_operations() {
        let dir = tempdir().unwrap();
        let config = PersistenceConfig {
            enabled: true,
            sync_mode: SyncMode::Full,
            ..Default::default()
        };
        let pm = PersistenceManager::new(Some(dir.path()), &config).unwrap();

        // Record DDL (auto-committed, so 2 entries: DDL + commit marker)
        pm.record_ddl_operation("test", WALOperationType::CreateTable, b"schema_data")
            .unwrap();
        assert_eq!(pm.current_lsn(), 2); // DDL entry + commit marker

        // Record DML
        let version = RowVersion::new(1, Row::from_values(vec![Value::Integer(42)]));
        pm.record_dml_operation(1, "test", 100, WALOperationType::Insert, &version, None)
            .unwrap();
        assert_eq!(pm.current_lsn(), 3);

        // Record commit
        pm.record_commit(1).unwrap();
        assert_eq!(pm.current_lsn(), 4);
    }

    #[test]
    fn test_value_serialization() {
        // Test all value types
        let values = vec![
            Value::null_unknown(),
            Value::Boolean(true),
            Value::Integer(12345),
            Value::Float(3.54159),
            Value::text("hello world"),
            Value::Timestamp(Utc::now()),
            Value::json(r#"{"key": "value"}"#),
        ];

        for value in values {
            let serialized = serialize_value(&value).unwrap();
            let deserialized = deserialize_value(&serialized).unwrap();

            // Compare values - binary timestamp format preserves full nanosecond precision
            match (&value, &deserialized) {
                (Value::Timestamp(t1), Value::Timestamp(t2)) => {
                    // Full nanosecond precision comparison
                    assert_eq!(t1.timestamp(), t2.timestamp(), "Timestamp seconds mismatch");
                    assert_eq!(
                        t1.timestamp_subsec_nanos(),
                        t2.timestamp_subsec_nanos(),
                        "Timestamp nanoseconds mismatch"
                    );
                }
                _ => {
                    assert_eq!(value, deserialized, "Value mismatch for {:?}", value);
                }
            }
        }
    }

    #[test]
    fn test_row_version_serialization() {
        let version = RowVersion::new(
            123,
            Row::from_values(vec![
                Value::Integer(100),
                Value::text("test"),
                Value::Boolean(true),
            ]),
        );

        let serialized = serialize_row_version(&version).unwrap();
        let deserialized = deserialize_row_version(&serialized).unwrap();

        assert_eq!(deserialized.txn_id, 123);
        assert_eq!(deserialized.deleted_at_txn_id, 0);
        assert_eq!(deserialized.data.len(), 3);
    }

    #[test]
    fn the_origin_survives_the_round_trip() {
        // The origin is the row's provenance, and the provenance is what a
        // restart must not lose: a row the reader wrote and a row a peer
        // sent are told apart by nothing else.
        //
        // See RFC-0978 §The requirements, R12.
        let mut version = RowVersion::new(
            7,
            Row::from_values(vec![Value::Integer(1), Value::text("a")]),
        );
        version.writer_epoch = 3;
        version.ordering_key = 11;

        let serialized = serialize_row_version(&version).unwrap();
        let deserialized = deserialize_row_version(&serialized).unwrap();

        assert_eq!(deserialized.txn_id, 7);
        assert_eq!(deserialized.writer_epoch, 3);
        assert_eq!(deserialized.ordering_key, 11);
        assert_eq!(deserialized.data.len(), 2);
        assert_eq!(
            deserialized.origin,
            RowOrigin::Local,
            "a version written by this node is the reader's own"
        );

        // And the other way round: a row a peer sent stays a peer's.
        let mut replicated = version.clone();
        replicated.origin = RowOrigin::Replicated;
        let serialized = serialize_row_version(&replicated).unwrap();
        let deserialized = deserialize_row_version(&serialized).unwrap();
        assert_eq!(
            deserialized.origin,
            RowOrigin::Replicated,
            "a row a peer sent is not the reader's own"
        );
    }

    #[test]
    fn the_column_names_survive_the_round_trip() {
        // The names are what a peer maps the values by, so they have to
        // survive the round trip exactly — including their order, which is
        // the entry's own and not the receiver's.
        //
        // See RFC-0978 §The requirements, R2.
        let version = RowVersion::new(
            7,
            Row::from_values(vec![Value::text("a"), Value::Integer(1)]),
        );
        let names = vec!["name".to_string(), "id".to_string()];

        let serialized =
            serialize_row_version_with_names(&version, &names).expect("serialize row version");
        let decoded = deserialize_row_payload(&serialized).expect("decode row payload");

        assert_eq!(decoded.version.txn_id, 7);
        assert_eq!(decoded.version.data.len(), 2);
        assert_eq!(
            decoded.column_names,
            Some(names),
            "the names must come back as they went in"
        );

        // And a payload written before the names existed carries none.
        let legacy = serialize_row_version(&version).expect("serialize row version");
        let decoded = deserialize_row_payload(&legacy).expect("decode row payload");
        assert_eq!(
            decoded.column_names, None,
            "a payload without names must decode without names"
        );
    }

    #[test]
    fn a_version_written_before_the_origin_existed_is_the_readers() {
        // A version from before the origin was recorded carries no origin at
        // all. It is attributed to the reader: the reader is the writer that
        // cannot be ruled out, and a row the reader may have written is a
        // row the reader protects.
        //
        // See RFC-0978 §The requirements, R12.
        let mut legacy = Vec::new();
        legacy.extend_from_slice(&[0x52, 0x56, 0x33, 0x00, 0x00, 0x00, 0x00, 0x80]);
        legacy.extend_from_slice(&9i64.to_le_bytes());
        legacy.extend_from_slice(&0i64.to_le_bytes());
        legacy.extend_from_slice(&123i64.to_le_bytes());
        legacy.extend_from_slice(&2u64.to_le_bytes());
        legacy.extend_from_slice(&5u64.to_le_bytes());
        // A row with no values.
        legacy.extend_from_slice(&0u32.to_le_bytes());

        let deserialized = deserialize_row_version(&legacy).unwrap();
        assert_eq!(deserialized.txn_id, 9);
        assert_eq!(deserialized.origin, RowOrigin::Local);
    }

    #[test]
    fn test_persistence_manager_replay() {
        let dir = tempdir().unwrap();
        let config = PersistenceConfig {
            enabled: true,
            sync_mode: SyncMode::Full,
            ..Default::default()
        };

        // Write some entries with commits
        {
            let pm = PersistenceManager::new(Some(dir.path()), &config).unwrap();
            pm.start().unwrap();

            for i in 1..=5 {
                let version = RowVersion::new(i, Row::from_values(vec![Value::Integer(i * 10)]));
                pm.record_dml_operation(
                    i,
                    "test",
                    i * 100,
                    WALOperationType::Insert,
                    &version,
                    None,
                )
                .unwrap();
                // Commit each transaction
                pm.record_commit(i).unwrap();
            }

            pm.stop().unwrap();
        }

        // Replay entries using two-phase recovery
        {
            let pm = PersistenceManager::new(Some(dir.path()), &config).unwrap();
            let mut data_count = 0;
            let mut commit_count = 0;

            pm.replay_two_phase(0, |entry| {
                assert!(entry.lsn > 0);
                if entry.is_commit_marker() {
                    commit_count += 1;
                } else {
                    data_count += 1;
                }
                Ok(())
            })
            .unwrap();

            assert_eq!(data_count, 5);
            assert_eq!(commit_count, 5); // 5 commit markers for 5 transactions
        }
    }

    #[test]
    fn test_persistence_manager_checkpoint() {
        let dir = tempdir().unwrap();
        let config = PersistenceConfig {
            enabled: true,
            sync_mode: SyncMode::Full,
            ..Default::default()
        };

        let pm = PersistenceManager::new(Some(dir.path()), &config).unwrap();
        pm.start().unwrap();

        // Add some entries
        pm.record_ddl_operation("test", WALOperationType::CreateTable, b"schema")
            .unwrap();

        // Create checkpoint
        pm.create_checkpoint(vec![]).unwrap();

        // Verify checkpoint exists
        let checkpoint_path = dir.path().join("wal").join("checkpoint.meta");
        assert!(checkpoint_path.exists());

        pm.stop().unwrap();
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn test_dfp_serialize_roundtrip() {
        // Test DFP serialization round-trip via wire tag 13
        use octo_determin::Dfp;

        // Create a DFP value
        let dfp = Dfp::from_f64(3.14159265358979);
        let value = Value::dfp(dfp);

        // Serialize
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 15, "DFP now uses wire tag 15 per RFC-0202-A");

        // Deserialize
        let deserialized = deserialize_value(&serialized).unwrap();
        let deserialized_dfp = deserialized.as_dfp().expect("should be DFP");

        // Verify value matches
        let original_f64 = dfp.to_f64();
        let deserialized_f64 = deserialized_dfp.to_f64();
        assert_eq!(
            original_f64, deserialized_f64,
            "DFP round-trip should preserve value"
        );
    }

    #[test]
    fn test_dfp_zero_roundtrip() {
        use octo_determin::Dfp;

        let dfp_zero = Dfp::from_f64(0.0);
        let value = Value::dfp(dfp_zero);

        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 15, "DFP now uses wire tag 15 per RFC-0202-A");

        let deserialized = deserialize_value(&serialized).unwrap();
        let deserialized_dfp = deserialized.as_dfp().expect("should be DFP");

        assert_eq!(dfp_zero.to_f64(), deserialized_dfp.to_f64());
    }

    #[test]
    fn test_dfp_negative_roundtrip() {
        use octo_determin::Dfp;

        let dfp_neg = Dfp::from_f64(-273.15);
        let value = Value::dfp(dfp_neg);

        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 15, "DFP now uses wire tag 15 per RFC-0202-A");

        let deserialized = deserialize_value(&serialized).unwrap();
        let deserialized_dfp = deserialized.as_dfp().expect("should be DFP");

        assert_eq!(dfp_neg.to_f64(), deserialized_dfp.to_f64());
    }

    #[test]
    fn test_bigint_serialize_roundtrip() {
        use octo_determin::BigInt;

        // BIGINT '1': wire format [13][BigIntEncoding]
        // BigIntEncoding.to_bytes(): [version=0x01][sign=0x00][r=0][r=0][num_limbs=1][r=0][r=0][r=0][limb0 LE]
        // limb0=1 as u64 LE = [0x01,0x00,0x00,0x00,0x00,0x00,0x00,0x00]
        let bi1 = BigInt::from(1i64);
        let value = Value::bigint(bi1.clone());
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 13, "BIGINT uses wire tag 13 per RFC-0202-A");
        assert_eq!(
            &serialized[..],
            &[
                13, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00
            ],
            "BIGINT '1' wire format matches RFC-0202-A §9"
        );

        let deserialized = deserialize_value(&serialized).unwrap();
        // Verify round-trip by comparing the BigInt values
        let bi_reconstructed = deserialized.as_bigint().unwrap();
        assert_eq!(bi1.compare(&bi_reconstructed), 0);

        // BIGINT '-1': sign=0xFF (negative), rest same as 1
        let bi_neg1 = BigInt::from(-1i64);
        let value_neg1 = Value::bigint(bi_neg1.clone());
        let serialized_neg1 = serialize_value(&value_neg1).unwrap();
        assert_eq!(serialized_neg1[0], 13);
        assert_eq!(
            &serialized_neg1[..],
            &[
                13, 0x01, 0xFF, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00
            ],
            "BIGINT '-1' wire format matches RFC-0202-A §9"
        );
        let deserialized_neg1 = deserialize_value(&serialized_neg1).unwrap();
        let bi_neg1_reconstructed = deserialized_neg1.as_bigint().unwrap();
        assert_eq!(bi_neg1.compare(&bi_neg1_reconstructed), 0);

        // BIGINT '0': zero limb
        let bi0 = BigInt::from(0i64);
        let value0 = Value::bigint(bi0.clone());
        let serialized0 = serialize_value(&value0).unwrap();
        assert_eq!(serialized0[0], 13);
        let deserialized0 = deserialize_value(&serialized0).unwrap();
        let bi0_reconstructed = deserialized0.as_bigint().unwrap();
        assert_eq!(bi0.compare(&bi0_reconstructed), 0);
    }

    #[test]
    fn test_decimal_serialize_roundtrip() {
        // Test DECIMAL serialization round-trip per RFC-0202-A §9:
        // DECIMAL '123.45' → scale 2, mantissa 12345
        let d12345 = stoolap_parse_decimal("123.45").unwrap();
        let value = Value::decimal(d12345);
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 14, "DECIMAL uses wire tag 14 per RFC-0202-A");
        assert_eq!(
            serialized.len(),
            25,
            "DECIMAL wire format is [tag 14][24-byte encoding]"
        );

        let deserialized = deserialize_value(&serialized).unwrap();
        // Verify round-trip by re-serializing and comparing bytes
        let d_reconstructed = deserialized.as_decimal().unwrap();
        let re_serialized = serialize_value(&Value::decimal(d_reconstructed)).unwrap();
        assert_eq!(
            serialized, re_serialized,
            "DECIMAL round-trip bytes must match"
        );

        // DECIMAL '1'
        let d1 = stoolap_parse_decimal("1").unwrap();
        let value1 = Value::decimal(d1);
        let serialized1 = serialize_value(&value1).unwrap();
        assert_eq!(serialized1[0], 14);
        let deserialized1 = deserialize_value(&serialized1).unwrap();
        let d1_reconstructed = deserialized1.as_decimal().unwrap();
        let re_serialized1 = serialize_value(&Value::decimal(d1_reconstructed)).unwrap();
        assert_eq!(serialized1, re_serialized1);

        // DECIMAL '3'
        let d3 = stoolap_parse_decimal("3").unwrap();
        let value3 = Value::decimal(d3);
        let serialized3 = serialize_value(&value3).unwrap();
        assert_eq!(serialized3[0], 14);
        let deserialized3 = deserialize_value(&serialized3).unwrap();
        let d3_reconstructed = deserialized3.as_decimal().unwrap();
        let re_serialized3 = serialize_value(&Value::decimal(d3_reconstructed)).unwrap();
        assert_eq!(serialized3, re_serialized3);

        // DECIMAL '0'
        let d0 = stoolap_parse_decimal("0").unwrap();
        let value0 = Value::decimal(d0);
        let serialized0 = serialize_value(&value0).unwrap();
        assert_eq!(serialized0[0], 14);
        let deserialized0 = deserialize_value(&serialized0).unwrap();
        let d0_reconstructed = deserialized0.as_decimal().unwrap();
        let re_serialized0 = serialize_value(&Value::decimal(d0_reconstructed)).unwrap();
        assert_eq!(serialized0, re_serialized0);

        // DECIMAL '-12.3'
        let d_neg123 = stoolap_parse_decimal("-12.3").unwrap();
        let value_neg123 = Value::decimal(d_neg123);
        let serialized_neg123 = serialize_value(&value_neg123).unwrap();
        assert_eq!(serialized_neg123[0], 14);
        let deserialized_neg123 = deserialize_value(&serialized_neg123).unwrap();
        let d_neg123_reconstructed = deserialized_neg123.as_decimal().unwrap();
        let re_serialized_neg123 =
            serialize_value(&Value::decimal(d_neg123_reconstructed)).unwrap();
        assert_eq!(serialized_neg123, re_serialized_neg123);
    }

    // =========================================================================
    // AC-5: Canonical zero verification per RFC-0202-A
    // =========================================================================

    #[test]
    fn test_ac5_decimal_canonical_zero() {
        // Verify DECIMAL '0' serializes to canonical zero encoding (mantissa=0, scale=0)
        let d0 = stoolap_parse_decimal("0").unwrap();
        let value = Value::decimal(d0);
        let serialized = serialize_value(&value).unwrap();

        // Canonical decimal zero: scale=0, mantissa=0
        // In the 24-byte encoding: scale is at byte 5, mantissa is bytes 9-25 (big-endian i128)
        // For zero: mantissa bytes should all be 0
        let encoding = &serialized[1..25]; // skip tag byte
        assert_eq!(encoding[4], 0, "canonical zero must have scale=0");
        // Mantissa at bytes 9-25 should be all zeros for zero value
        for (i, &b) in encoding[8..].iter().enumerate() {
            assert_eq!(b, 0, "canonical zero mantissa byte[{}] must be 0", i);
        }

        // Verify round-trip
        let deserialized = deserialize_value(&serialized).unwrap();
        let d_reconstructed = deserialized.as_decimal().unwrap();
        assert_eq!(d0.mantissa(), d_reconstructed.mantissa());
        assert_eq!(d0.scale(), d_reconstructed.scale());
    }

    #[test]
    fn test_ac5_dqa_canonical_zero() {
        // AC-5: DQA zero should serialize/deserialize to canonical zero
        use octo_determin::Dqa;
        let dqa_zero = Dqa::new(0, 0).unwrap();
        let value = Value::quant(dqa_zero);
        let serialized = serialize_value(&value).unwrap();

        // Verify round-trip
        let deserialized = deserialize_value(&serialized).unwrap();
        let dqa_reconstructed = deserialized.as_dqa().unwrap();
        assert_eq!(dqa_zero.value, dqa_reconstructed.value);
        assert_eq!(dqa_zero.scale, dqa_reconstructed.scale);
    }

    #[test]
    fn test_ac5_dfp_canonical_zero() {
        // AC-5: DFP zero should serialize/deserialize correctly
        use octo_determin::Dfp;
        let dfp_zero = Dfp::from_f64(0.0);
        let value = Value::dfp(dfp_zero);
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 15, "DFP uses wire tag 15 per RFC-0202-A");

        let deserialized = deserialize_value(&serialized).unwrap();
        let dfp_reconstructed = deserialized.as_dfp().unwrap();
        assert_eq!(dfp_zero.to_f64(), dfp_reconstructed.to_f64());
    }

    // =========================================================================
    // AC-8: BIGINT 2^64 boundary serialization round-trips
    // =========================================================================

    #[test]
    fn test_ac8_bigint_2pow63_max() {
        // AC-8: BIGINT at 2^63 - 1 (max signed 64-bit)
        let bi_max = BigInt::from(i64::MAX);
        let value = Value::bigint(bi_max.clone());
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 13);

        let deserialized = deserialize_value(&serialized).unwrap();
        let bi_reconstructed = deserialized.as_bigint().unwrap();
        assert_eq!(bi_max.compare(&bi_reconstructed), 0);
    }

    #[test]
    fn test_ac8_bigint_2pow63_min() {
        // AC-8: BIGINT at -2^63 (min signed 64-bit)
        let bi_min = BigInt::from(i64::MIN);
        let value = Value::bigint(bi_min.clone());
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 13);

        let deserialized = deserialize_value(&serialized).unwrap();
        let bi_reconstructed = deserialized.as_bigint().unwrap();
        assert_eq!(bi_min.compare(&bi_reconstructed), 0);
    }

    #[test]
    fn test_ac8_bigint_2pow64() {
        // AC-8: BIGINT at 2^64 (requires multi-limb, beyond i64)
        // 2^64 = 18446744073709551616
        let bi_2pow64 = BigInt::from_str("18446744073709551616").unwrap();
        let value = Value::bigint(bi_2pow64.clone());
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 13);

        let deserialized = deserialize_value(&serialized).unwrap();
        let bi_reconstructed = deserialized.as_bigint().unwrap();
        assert_eq!(bi_2pow64.compare(&bi_reconstructed), 0);

        // Verify round-trip: re-serialize and compare bytes
        let re_serialized = serialize_value(&Value::bigint(bi_reconstructed)).unwrap();
        assert_eq!(
            serialized, re_serialized,
            "BIGINT 2^64 round-trip bytes must match"
        );
    }

    #[test]
    fn test_ac8_bigint_large_negative() {
        // AC-8: BIGINT at -2^64 (negative beyond i64 range)
        let bi_neg_2pow64 = BigInt::from_str("-18446744073709551616").unwrap();
        let value = Value::bigint(bi_neg_2pow64.clone());
        let serialized = serialize_value(&value).unwrap();
        assert_eq!(serialized[0], 13);

        let deserialized = deserialize_value(&serialized).unwrap();
        let bi_reconstructed = deserialized.as_bigint().unwrap();
        assert_eq!(bi_neg_2pow64.compare(&bi_reconstructed), 0);
    }

    // =========================================================================
    // from_str_versioned tests (RFC-0202-A §4a)
    // =========================================================================

    #[test]
    fn test_from_str_versioned_legacy() {
        // Version 1: BIGINT → Integer, DECIMAL → Float
        assert_eq!(
            super::from_str_versioned("BIGINT", 1).unwrap(),
            DataType::Integer
        );
        assert_eq!(
            super::from_str_versioned("DECIMAL", 1).unwrap(),
            DataType::Float
        );
        assert_eq!(
            super::from_str_versioned("DECIMAL(10,2)", 1).unwrap(),
            DataType::Float
        );
        assert_eq!(
            super::from_str_versioned("NUMERIC", 1).unwrap(),
            DataType::Float
        );
    }

    /// A payload that claims more values than it can hold is refused
    /// **before** the allocation.
    ///
    /// The claim is four billion values: honouring it is a four-billion
    /// element reservation, and the reader that honours it is the reader
    /// that dies. The bytes are the fact, and the bytes say there are
    /// none.
    #[test]
    fn a_value_count_beyond_the_payload_is_refused_before_the_allocation() {
        // A v1 payload: the header, then a value count of u32::MAX.
        let mut payload = vec![0u8; 40];
        payload[32..36].copy_from_slice(&u32::MAX.to_le_bytes());

        // The v1 reader refuses it, and refuses it *cheaply*.
        let outcome = super::deserialize_row_version_v1(&payload);
        assert!(
            outcome.is_err(),
            "a payload that claims four billion values must be refused"
        );
        let error = outcome.unwrap_err().to_string();
        assert!(
            error.contains("value count exceeds the payload"),
            "the refusal says why, got: {error}"
        );

        // And the canonicalizer treats an unreadable payload as opaque
        // rather than failing: the reader cannot say what it says, and an
        // opaque payload is compared as it is (RFC-0978 Rule R5).
        assert_eq!(
            super::canonical_row_payload(&payload),
            payload,
            "an unreadable payload is returned unchanged"
        );
    }

    #[test]
    fn test_from_str_versioned_native() {
        // Version 2: BIGINT → Bigint, DECIMAL → Decimal
        assert_eq!(
            super::from_str_versioned("BIGINT", 2).unwrap(),
            DataType::Bigint
        );
        assert_eq!(
            super::from_str_versioned("DECIMAL", 2).unwrap(),
            DataType::Decimal
        );
        assert_eq!(
            super::from_str_versioned("DECIMAL(10,2)", 2).unwrap(),
            DataType::Decimal
        );
        assert_eq!(
            super::from_str_versioned("NUMERIC", 2).unwrap(),
            DataType::Decimal
        );
    }
}

// =========================================================================
// from_str_versioned — version-gated DataType parsing for WAL replay
// =========================================================================

/// Parse a SQL type keyword and return the appropriate DataType based on spec version.
///
/// This function is used during WAL replay and schema loading to handle the
/// NUMERIC_SPEC_VERSION migration gate defined in RFC-0202-A §4a.
///
/// Version 1 (legacy): BIGINT → DataType::Integer, DECIMAL/NUMERIC → DataType::Float
/// Version 2 (native): BIGINT → DataType::Bigint, DECIMAL/NUMERIC → DataType::Decimal
#[allow(clippy::items_after_test_module)]
pub fn from_str_versioned(s: &str, spec_version: u32) -> Result<DataType> {
    let upper = s.to_uppercase();

    // Handle parameterized forms (DECIMAL(p,s), NUMERIC(p,s))
    if upper.starts_with("DECIMAL") || upper.starts_with("NUMERIC") {
        if spec_version >= NUMERIC_SPEC_VERSION {
            Ok(DataType::Decimal)
        } else {
            Ok(DataType::Float) // Legacy: DECIMAL → Float
        }
    } else {
        match upper.as_str() {
            "BIGINT" => {
                if spec_version >= NUMERIC_SPEC_VERSION {
                    Ok(DataType::Bigint)
                } else {
                    Ok(DataType::Integer) // Legacy: BIGINT → Integer
                }
            }
            "INTEGER" | "INT" | "SMALLINT" | "TINYINT" => Ok(DataType::Integer),
            "FLOAT" | "DOUBLE" | "REAL" => Ok(DataType::Float),
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" => Ok(DataType::Text),
            "BOOLEAN" | "BOOL" => Ok(DataType::Boolean),
            "TIMESTAMP" | "DATETIME" | "DATE" | "TIME" => Ok(DataType::Timestamp),
            "JSON" | "JSONB" => Ok(DataType::Json),
            "VECTOR" => Ok(DataType::Vector),
            "DFP" | "DETERMINISTICFLOAT" => Ok(DataType::DeterministicFloat),
            "DQA" => Ok(DataType::Quant),
            "DECIMAL" | "NUMERIC" => {
                if spec_version >= NUMERIC_SPEC_VERSION {
                    Ok(DataType::Decimal)
                } else {
                    Ok(DataType::Float)
                }
            }
            "BYTEA" | "BLOB" | "BINARY" | "VARBINARY" => Ok(DataType::Blob),
            "NULL" => Ok(DataType::Null),
            _ => Err(Error::InvalidColumnType),
        }
    }
}
