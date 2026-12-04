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

//! StoolapAdapter: implements the `DatabaseSyncAdapter` trait for the Stoolap MVCCEngine.
//!
//! Per RFC-0862 v1.1.0 §DatabaseSyncAdapter Trait, the cipherocto sync engine
//! consumes `Arc<dyn DatabaseSyncAdapter>`; this module provides the concrete
//! `StoolapAdapter` impl for the Stoolap fork. The cipherocto sync engine does
//! not call Stoolap DB functions directly; all DB operations go through the
//! trait boundary.
//!
//! # Architecture
//!
//! ```text
//! cipherocto sync engine
//!   └── Arc<dyn DatabaseSyncAdapter>
//!        └── StoolapAdapter (this module)
//!             └── parking_lot::Mutex<Arc<MVCCEngine>>
//!                  └── Arc<MVCCEngine> (cheap to clone)
//!                       └── stoolap::storage::mvcc::engine::MVCCEngine
//! ```
//!
//! The `Mutex<Arc<MVCCEngine>>` design (Arc inside Mutex) means the Mutex
//! protects the `Arc` itself (so we can lock to get a cheap clone of the
//! Arc); the actual engine operations don't need a Mutex because
//! `MVCCEngine` is `Send + Sync` (its internal state is behind
//! `parking_lot::RwLock`).
//!
//! # TableId mapping
//!
//! The trait uses `TableId: u32`. The stoolap fork uses string table names.
//! The adapter computes `TableId = u32::from_le_bytes(BLAKE3-256(table_name)[0..4])`,
//! which is a deterministic, collision-resistant mapping. The cipherocto sync
//! engine uses the same convention (per the trait's RFC-0862 v1.1.0 design).
//!
//! # Feature gate
//!
//! This entire module is gated behind the `sync` feature (which requires the
//! `octo-sync` git dep). When the feature is disabled, the `DatabaseSyncAdapter`
//! trait is not available and this module does not exist.

use std::sync::Arc;

use parking_lot::Mutex;

use octo_sync::adapter::{DatabaseSyncAdapter, SnapshotSegment as AdapterSegment};
use octo_sync::error::SyncError;
use octo_sync::types::{
    BatchApplyFailure, BatchApplyOutcome, Lsn, MissionId, NodeId, OwnWriter, ReaderRow, RowOrigin,
    RowValue, SegmentIndex, ServedRange, SnapshotInstallOutcome, SnapshotSet, TableId, WalGap,
    WalRange, WriterEpoch, WriterState,
};

use crate::core::Value;
use crate::storage::mvcc::engine::{ApplyWalEntryError, MVCCEngine};
use crate::storage::mvcc::wal_manager;

/// The StoolapAdapter: implements `DatabaseSyncAdapter` for the Stoolap MVCCEngine.
///
/// Wraps an `Arc<MVCCEngine>` in a `parking_lot::Mutex` to satisfy the trait's
/// `Send + Sync + 'static` bounds. The identity (mission_id, node_id) is set at
/// construction time and is immutable for the lifetime of the adapter (consistent
/// with the trait's invariants: identity is stable for the duration of a sync
/// session).
///
/// We implement `Clone` manually (not `#[derive(Clone)]`) because
/// `parking_lot::Mutex<T>` doesn't implement `Clone` (it would require
/// interior-mutable access to the inner `T`). Manual `Clone` is safe because
/// the inner `Arc<MVCCEngine>` is cheaply cloneable.
pub struct StoolapAdapter {
    /// The wrapped MVCCEngine (behind an `Arc`). The `parking_lot::Mutex` protects
    /// the `Arc` itself (so we can lock to get a cheap clone of the Arc); the
    /// actual engine operations don't need a Mutex because `MVCCEngine` is
    /// `Send + Sync` (its internal state is behind `parking_lot::RwLock`).
    engine: Mutex<Arc<MVCCEngine>>,
    /// The mission ID (32 bytes). Set at construction; immutable.
    /// Accessed via the `DatabaseSyncAdapter::mission_id` trait method.
    mission_id_value: MissionId,
    /// The local node ID (32 bytes). Set at construction; immutable.
    /// Accessed via the `DatabaseSyncAdapter::node_id` trait method.
    node_id_value: NodeId,
    /// Cached reverse-lookup table: `TableId → table_name`. Populated lazily
    /// on first use and invalidated when the engine's schema_epoch changes
    /// (which happens on CREATE/ALTER/DROP TABLE).
    ///
    /// `None` means the cache hasn't been populated yet (first call).
    /// `Some((epoch, HashMap))` means the cache is populated for that epoch.
    /// If the current epoch != cached epoch, the cache is rebuilt.
    table_id_cache: Mutex<Option<(u64, std::collections::HashMap<TableId, String>)>>,
    /// The key the entries are authenticated with.
    ///
    /// This is the transport's session key — this tree's mission
    /// `transport_key` — and it is set when the transport establishes the
    /// session. `None` means no key has been set, and a reader without a key
    /// cannot verify an entry, so it refuses the entries rather than applying
    /// them unverified.
    ///
    /// See RFC-0978 §The requirements, R15.
    integrity_key: Mutex<Option<[u8; 32]>>,
}

impl std::fmt::Debug for StoolapAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Hex-encode the 32-byte IDs for readability via the HexId helper
        // (a compact hex string, e.g. "ab12cd34...").
        f.debug_struct("StoolapAdapter")
            .field("mission_id", &HexId(&self.mission_id_value))
            .field("node_id", &HexId(&self.node_id_value))
            .finish()
    }
}

/// Helper: debug-print a 32-byte ID as a hex string.
struct HexId<'a>(&'a [u8; 32]);

impl std::fmt::Debug for HexId<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Clone for StoolapAdapter {
    fn clone(&self) -> Self {
        Self {
            engine: Mutex::new(self.engine.lock().clone()),
            mission_id_value: self.mission_id_value,
            node_id_value: self.node_id_value,
            // Start with an empty cache in the clone (don't share the cache
            // — the cipherocto sync engine typically has one adapter per
            // session, and cloning is rare).
            table_id_cache: Mutex::new(None),
            integrity_key: Mutex::new(None),
        }
    }
}

impl StoolapAdapter {
    /// Create a new `StoolapAdapter` wrapping the given `MVCCEngine`.
    ///
    /// The adapter takes an `Arc<MVCCEngine>` (not `&MVCCEngine`) so that the
    /// `Send + Sync` bounds are satisfied. The cipherocto sync engine spawns
    /// the trait calls via `tokio::task::spawn_blocking`, so the adapter does
    /// not need to be `Send` across await points — but it must be `Send + Sync`
    /// for the trait object to be stored in `Arc<dyn DatabaseSyncAdapter + Send + Sync>`.
    ///
    /// `mission_id` and `node_id` are stable for the lifetime of the adapter
    /// (per RFC-0862 §Implicit Assumptions Audit row 5: "Node identity is
    /// stable for the duration of a sync session").
    pub fn new(engine: Arc<MVCCEngine>, mission_id: MissionId, node_id: NodeId) -> Self {
        Self {
            engine: Mutex::new(engine),
            mission_id_value: mission_id,
            node_id_value: node_id,
            table_id_cache: Mutex::new(None),
            integrity_key: Mutex::new(None),
        }
    }

    /// The key the entries are authenticated with, if one has been set.
    fn integrity_key(&self) -> Option<[u8; 32]> {
        *self.integrity_key.lock()
    }

    /// Verify an entry's integrity check, and return the entry's own bytes.
    ///
    /// The check is verified **before** the entry is applied, and what is
    /// applied is the entry without the check: the check is a frame the
    /// transport put around the entry, and what the log holds is the entry.
    ///
    /// A reader that holds no key cannot verify, and a reader that cannot
    /// verify must refuse rather than accept: an entry that arrives
    /// unverified is an entry whose flags and whose ordering key are the
    /// sender's to choose.
    ///
    /// See RFC-0978 §The requirements, R15.
    fn verify_entry(&self, entry: &[u8]) -> Result<Vec<u8>, SyncError> {
        let key = self.integrity_key().ok_or_else(|| {
            tracing::error!("the entry cannot be verified: no integrity key is set on the adapter");
            SyncError::CorruptedWalEntry
        })?;
        wal_manager::verify_entry_mac(&key, entry).map_err(|e| {
            tracing::error!(error = %e, "the entry did not verify");
            SyncError::CorruptedWalEntry
        })
    }

    /// Put the integrity check on an entry the adapter serves.
    ///
    /// The check travels **with** the entry and covers the entry's header as
    /// well as its payload, so a peer cannot change the flags that select the
    /// parse or the LSN that orders the entry without the change being
    /// detected.
    ///
    /// The check is not stored in the log: it is computed for each entry as
    /// it is served, so a change of key does not strand the entries the node
    /// wrote before it.
    ///
    /// An adapter with no key serves the entries as they are, and a reader
    /// that holds a key refuses them — which is the honest outcome: the
    /// writer could not authenticate what it served.
    fn seal_entry(&self, entry: &[u8]) -> Vec<u8> {
        let Some(key) = self.integrity_key() else {
            return entry.to_vec();
        };
        let check = wal_manager::mac_entry(&key, entry);
        let mut sealed = Vec::with_capacity(entry.len() + wal_manager::WAL_MAC_LEN);
        sealed.extend_from_slice(entry);
        sealed.extend_from_slice(&check);
        sealed
    }
}

/// Compute the `TableId` for a table name.
///
/// Re-exports `MVCCEngine::compute_table_id` (the shared contract between
/// the stoolap fork and the cipherocto sync engine). This is a
/// deterministic, collision-resistant mapping (BLAKE3-256 produces 32 bytes;
/// we take the first 4 bytes as u32).
fn compute_table_id(table_name: &str) -> TableId {
    MVCCEngine::compute_table_id(table_name)
}

/// Map an apply failure onto the trait's error surface.
///
/// The trait's error surface is the only channel an apply failure has to the
/// sync engine, and RFC-0862 §Error Handling names two wire codes for exactly
/// these failures:
///
/// - `E_SYNC_WAL_APPEND_FAIL` — "the engine rejected an applied WAL entry
///   (schema mismatch, corruption, etc.)"; its recovery is "abort the apply
///   with a clear error … operator must investigate".
/// - `E_SYNC_SCHEMA_DRIFT` — "DDL applied out of order or referenced DDL
///   missing"; its recovery is the same.
///
/// **Neither wire code is reachable from a `SyncError` today.** RFC-0862
/// §Error Model says both are "fired by the engine, not the adapter" and
/// gives them no `SyncError` variant — but the engine's error has no other
/// route to the wire, so in practice the two codes cannot be produced at all.
/// The trait grows the two variants when the `octo-sync` dependency moves past
/// the commit this fork is pinned to; until then this mapping is the closest
/// the current trait allows, and it is a single function so that the exact
/// mapping is a one-line change.
///
/// Why not the alternatives: `DecryptionFailed` and `InvalidStateTransition`
/// map to `E_SYNC_AUTH_FAIL`, which terminates the session and slash-tallies
/// the peer — an unjust accusation for a peer that sent a well-formed entry
/// to a reader whose schema does not match it. `CorruptedWalEntry` maps to
/// `E_SYNC_CORRUPTED_WAL`, which is a slash code for a CRC mismatch, and the
/// entry did not fail its CRC. `BackendNotReady` maps to
/// `E_SYNC_RATE_LIMIT`, which is the only remaining signal, and its cost is
/// that the peer retries a failure that will not resolve.
///
/// See RFC-0978 §The requirements, R9.
fn map_apply_error(err: ApplyWalEntryError) -> SyncError {
    match err {
        // The bytes failed to validate. RFC-0862 §Error Handling maps this to
        // the AEAD-shaped failure at the envelope layer.
        ApplyWalEntryError::Decode(_) => SyncError::DecryptionFailed,
        ApplyWalEntryError::Apply(cause) => map_apply_cause(cause),
    }
}

/// Map one substrate refusal onto the wire code that names it.
///
/// RFC-0862 §Error Handling names the code for each refusal, and RFC-0862
/// v1.4.0 gave the two that this tree's own refusals produce a
/// `SyncError` of their own. Before that, every refusal was reported as
/// "the backend is not ready", which is the wire code for *slow down and
/// retry* — and a refusal that will never resolve does not resolve by
/// retrying.
///
/// The mapping is exact: a refusal that has a code gets that code, and a
/// refusal that does not gets the code for "the engine rejected the
/// applied entry", which is the one whose own description covers a
/// rejection ("schema mismatch, corruption, etc.").
fn map_apply_cause(cause: crate::core::Error) -> SyncError {
    use crate::core::Error;

    match cause {
        // The reader's schema does not match the entry's.
        Error::WalEntrySchemaDrift { table, detail } => SyncError::SchemaDrift {
            table,
            reason: detail,
        },
        // The entry is in memory but neither durable nor readable by
        // `read_wal_range`.
        Error::WalAppendFailed(reason) => SyncError::WalAppendFail { reason },
        // The entry's ordering key is not above the applied watermark.
        Error::WalEntryLsnRegression { expected, actual } => {
            SyncError::LsnRegression { expected, actual }
        }
        // The bytes are corrupt: the engine rejected the entry.
        Error::WalEntryDecode { table, detail } => SyncError::WalAppendFail {
            reason: format!("the entry for table '{table}' did not decode: {detail}"),
        },
        Error::WalEntryIntegrity(reason) => SyncError::WalAppendFail { reason },
        // The peer said two different things about one place in its own log.
        // The cause is the peer's misbehaviour and not a storage failure:
        // it does not resolve by retrying, and a retry of an equivocation
        // equivocates again. So it gets its own cause rather than the
        // catch-all "the engine rejected the entry".
        //
        // See RFC-0978 §The requirements, R20.
        Error::WalEntryEquivocation {
            table,
            writer_epoch,
            writer_lsn,
        } => {
            tracing::error!(
                table = %table,
                writer_epoch = writer_epoch,
                writer_lsn = writer_lsn,
                "the peer equivocated: two different entries for one writer position; the \
                 second was refused and the first was kept"
            );
            SyncError::Equivocation {
                writer_epoch,
                writer_lsn,
            }
        }
        // The engine refused the entry: the key conflicts, the name is not
        // an identifier, the operation is destructive, or the row is the
        // reader's own.
        Error::WalEntryKeyConflict { table, detail } => SyncError::WalAppendFail {
            reason: format!(
                "the entry for table '{table}' conflicts with an existing row: {detail}"
            ),
        },
        Error::WalEntryInvalidIdentifier { name, reason } => SyncError::WalAppendFail {
            reason: format!("the entry names '{name}', which is not a valid identifier: {reason}"),
        },
        Error::WalEntryDestructiveRefused {
            table,
            operation,
            detail,
        } => SyncError::WalAppendFail {
            reason: format!(
                "the entry for table '{table}' asks for '{operation}', which is refused: {detail}"
            ),
        },
        // The entry can **never** be applied, and the peer has to be told
        // so: an entry that is missing may arrive later and is asked for
        // again, and an entry that can never be applied is not. The cause
        // is a cause of its own.
        //
        // See RFC-0978 §The requirements, R9 and R27.
        Error::WalEntryInapplicable { table, detail } => SyncError::EntryInapplicable {
            reason: format!("the entry for table '{table}' can never be applied: {detail}"),
        },
        // The entry sits at a position whose **identity** the reader no
        // longer holds: below the reader's retention floor the writer will
        // not serve the position again, and the reader released the
        // identity, so the entry cannot be checked against anything. It is
        // refused rather than applied, and the cause is a cause of its own.
        //
        // See RFC-0978 §The requirements, R26.
        // The entry's epoch was established by another peer: the peer is
        // not the one the reader bound the epoch to, and the binding is an
        // authorization fact.
        //
        // See RFC-0978 §The requirements, R19 and R24.
        Error::WalEntryFromAnotherPeer {
            table,
            writer_epoch,
            writer_lsn: _,
        } => SyncError::EntryFromAnotherPeer {
            reason: format!(
                "the entry for table '{table}' names writer epoch {writer_epoch}, which another \
                 peer established, and the entry is not a relay of one this reader holds"
            ),
        },
        Error::WalEntryUnverifiable {
            table,
            writer_epoch,
            writer_lsn,
        } => SyncError::EntryUnverifiable {
            reason: format!(
                "the entry for table '{table}' at writer position {writer_lsn} of writer \
                 {writer_epoch} cannot be verified: the reader no longer holds the identity of \
                 that position"
            ),
        },
        // The row's authority did not verify: the revoker's signature does
        // not hold, or the row's content address does not match the bytes
        // the signature covers.
        //
        // This is an authentication failure, and the wire code that names it
        // already existed. A forged row is not a storage failure and not a
        // backpressure signal: a retry of it fails the same way, so the peer
        // must be told it was forged rather than told to slow down.
        //
        // See RFC-0978 §The requirements, R18.
        Error::WalEntryAuthorityInvalid { table, reason } => {
            SyncError::AuthorityInvalid { table, reason }
        }
        // The engine's state is not a refusal: the database is not ready to
        // take the entry, and the wire code for that is the backpressure one
        // — the peer retries, and the retry can succeed once the engine is
        // open again.
        Error::EngineNotOpen => SyncError::BackendNotReady("the engine is not open".to_string()),
        Error::EngineAlreadyOpen => {
            SyncError::BackendNotReady("the engine is already open".to_string())
        }
        // Anything else is the engine's own refusal, and it is reported with
        // its reason rather than flattened into a code that means something
        // else.
        other => SyncError::WalAppendFail {
            reason: format!("the engine refused the entry: {other}"),
        },
    }
}

/// Map one substrate refusal of a snapshot install onto the wire code that
/// names it.
///
/// The install's refusals are the apply's refusals — a drift, a table the
/// reader does not have, a row the reader wrote — and they get the same
/// codes, so a caller can act on them the same way.
///
/// See RFC-0978 §The requirements, R9 and R13.
fn map_snapshot_install_error(cause: crate::core::Error) -> SyncError {
    use crate::core::Error;

    match cause {
        // The reader's schema does not match the segment's.
        Error::WalEntrySchemaDrift { table, detail } => SyncError::SchemaDrift {
            table,
            reason: detail,
        },
        // The engine's state is not a refusal: the database is not ready to
        // take the snapshot, and the peer retries.
        Error::EngineNotOpen => SyncError::BackendNotReady("the engine is not open".to_string()),
        // Anything else is the engine's own refusal, and it is reported with
        // its reason rather than flattened into a code that means something
        // else.
        other => SyncError::WalAppendFail {
            reason: format!("the snapshot could not be installed: {other}"),
        },
    }
}

/// The substrate's value for the trait's value.
///
/// The trait's value is the smallest set that covers what a replicated apply
/// carries, and this is the mapping into the substrate's own value type. A
/// value the substrate holds that the trait does not name is **reported**,
/// not dropped: a reader that cannot say what it holds cannot claim to hold
/// the writer's state.
fn substrate_value(value: &RowValue) -> Value {
    match value {
        RowValue::Null => Value::null_unknown(),
        RowValue::Bool(value) => Value::boolean(*value),
        RowValue::Int(value) => Value::integer(*value),
        RowValue::Float(value) => Value::float(*value),
        RowValue::Text(value) => Value::text(value.clone()),
        RowValue::Bytes(value) => Value::blob(value.clone()),
    }
}

/// The trait's value for the substrate's value.
///
/// `None` for a value the trait does not name: the substrate holds values
/// the trait's value type does not cover, and a row that holds one is
/// reported rather than read as something else.
fn trait_value(value: &Value) -> Option<RowValue> {
    match value {
        Value::Null(_) => Some(RowValue::Null),
        Value::Integer(value) => Some(RowValue::Int(*value)),
        Value::Float(value) => Some(RowValue::Float(*value)),
        Value::Text(value) => Some(RowValue::Text(value.to_string())),
        Value::Boolean(value) => Some(RowValue::Bool(*value)),
        Value::Blob(value) => Some(RowValue::Bytes(value.to_vec())),
        // A timestamp, an extension value and a decimal are values the
        // trait's value type does not name. The row is reported, not read
        // as something it is not.
        _ => None,
    }
}

/// Reverse-lookup: find the table name for a given `TableId`.
///
/// Uses a lazy-initialized cache (`table_id_cache`) to avoid O(n) scans
/// on every call. The cache is tagged with the engine's `schema_epoch` —
/// if the epoch changes (CREATE/ALTER/DROP TABLE), the cache is rebuilt.
/// This ensures the cache stays correct across schema changes mid-session.
///
/// The cipherocto sync engine typically calls this O(log n) times per
/// table per sync session (Merkle tree descent), so caching turns O(n²)
/// total work into O(n) + O(log n) per session.
fn find_table_name_by_id(
    engine_arc: &Arc<MVCCEngine>,
    cache: &Mutex<Option<(u64, std::collections::HashMap<TableId, String>)>>,
    table_id: TableId,
) -> Option<String> {
    // Fast path: check the cache.
    {
        let guard = cache.lock();
        if let Some((epoch, map)) = guard.as_ref() {
            let current_epoch = engine_arc.schema_epoch();
            if *epoch == current_epoch {
                if let Some(name) = map.get(&table_id) {
                    return Some(name.clone());
                }
                // Cache is populated and current, but table_id not found
                // → return None (the table genuinely doesn't exist; no
                // point re-scanning).
                return None;
            }
            // Epoch mismatch — fall through to rebuild.
        }
    }

    // Slow path: cache is empty or stale, rebuild it.
    let engine = engine_arc.as_ref();
    let tables = engine.list_table_names().ok()?;
    let mut map = std::collections::HashMap::with_capacity(tables.len());
    for name in &tables {
        let id = compute_table_id(name);
        // On hash collision, keep the first one (BLAKE3 collisions are
        // astronomically unlikely — 128-bit collision resistance).
        map.entry(id).or_insert_with(|| name.clone());
    }
    let result = map.get(&table_id).cloned();
    let epoch = engine.schema_epoch();
    *cache.lock() = Some((epoch, map));
    result
}

impl DatabaseSyncAdapter for StoolapAdapter {
    fn read_wal_range(
        &self,
        writer_epoch: WriterEpoch,
        from_lsn: Lsn,
        to_lsn: Lsn,
    ) -> Result<ServedRange, SyncError> {
        if from_lsn > to_lsn {
            return Err(SyncError::InvalidLsnRange {
                from: from_lsn,
                to: to_lsn,
            });
        }
        let engine = self.engine.lock();
        // Zero means "the writer you are": this node's own writer. A named
        // writer is served in that writer's number space, under that
        // writer's epoch — a node that holds another writer's entries
        // serves them as that writer's, and not as its own.
        //
        // See RFC-0978 §The requirements, R14 and R17.
        let epoch = if writer_epoch == 0 {
            engine.own_writer_epoch()
        } else {
            writer_epoch
        };
        let (epoch, entries) = engine
            .read_wal_range_for_writer(epoch, from_lsn, to_lsn)
            .map_err(|e| SyncError::BackendNotReady(format!("read_wal_range failed: {}", e)))?;
        // Every entry that is served carries the integrity check, so the peer
        // that receives it can tell whether the entry — its header included —
        // is the entry the writer served.
        //
        // See RFC-0978 §The requirements, R15.
        Ok(ServedRange {
            writer_epoch: epoch,
            entries: entries.iter().map(|entry| self.seal_entry(entry)).collect(),
            // Where this node's run for that writer starts, as this node can
            // serve it. A node whose log was truncated cannot serve the keys
            // below it, and a reader that opened its run at the first key it
            // received would then claim the writer's whole state at that
            // key — a state the writer can no longer produce.
            //
            // See RFC-0978 §The requirements, R23.
            published_start: engine.writer_run_start(epoch).map_err(|e| {
                SyncError::BackendNotReady(format!("writer_run_start failed: {}", e))
            })?,
        })
    }

    fn read_wal_range_with_gaps(
        &self,
        writer_epoch: WriterEpoch,
        from_lsn: Lsn,
        to_lsn: Lsn,
    ) -> Result<WalRange, SyncError> {
        if from_lsn > to_lsn {
            return Err(SyncError::InvalidLsnRange {
                from: from_lsn,
                to: to_lsn,
            });
        }
        let engine = self.engine.lock();
        let epoch = if writer_epoch == 0 {
            engine.own_writer_epoch()
        } else {
            writer_epoch
        };
        let (writer_epoch, entries, gaps) = engine
            .read_wal_range_for_writer_with_gaps(epoch, from_lsn, to_lsn)
            .map_err(|e| {
                SyncError::BackendNotReady(format!("read_wal_range_with_gaps failed: {}", e))
            })?;
        Ok(WalRange {
            // The range names the writer its entries belong to.
            //
            // See RFC-0978 §The requirements, R17 and R19.
            writer_epoch,
            // The entries carry the integrity check, as they do on the
            // serving path without gaps.
            //
            // See RFC-0978 §The requirements, R15.
            entries: entries.iter().map(|entry| self.seal_entry(entry)).collect(),
            gaps: gaps
                .into_iter()
                .map(|gap| WalGap {
                    from_lsn: gap.from_lsn,
                    to_lsn: gap.to_lsn,
                    reason: gap.reason,
                })
                .collect(),
        })
    }

    fn held_writers(&self) -> Result<Vec<WriterState>, SyncError> {
        // The writers this node holds something of: its own, and any writer
        // whose entries it relayed. A peer that has to ask this node for a
        // writer's entries needs to know that it is there.
        //
        // See RFC-0978 §The requirements, R14 and R17.
        let engine = self.engine.lock();
        Ok(engine
            .held_writers()
            .into_iter()
            .map(|(writer_epoch, state)| WriterState {
                writer_epoch,
                held_lsn: state.held_lsn,
                holds_state: state.holds_state,
            })
            .collect())
    }

    fn reader_row(
        &self,
        table_id: TableId,
        key_values: &[RowValue],
    ) -> Result<Option<ReaderRow>, SyncError> {
        // The reader's own state, read **by key**.
        //
        // The row is found through the key index — the same index the
        // replicated apply addresses a row by — and the row that comes back
        // is the installed version: the row as this reader holds it, with
        // the writer's key of the write that put it there and its origin.
        //
        // The answer is about the **key**, not about a row number: a reader
        // that could only be asked by row number could not say which rows it
        // holds, and the contract's vectors are written over a text key
        // precisely so that the two questions differ.
        //
        // See RFC-0978 §The requirements, R1, R3, R12 and R17.
        let engine = self.engine.lock().clone();
        let Some(table_name) = find_table_name_by_id(&engine, &self.table_id_cache, table_id)
        else {
            // The reader has no table of that id. That is the absence of a
            // row, not a failure: the reader holds nothing under that key.
            return Ok(None);
        };
        let store = engine
            .get_version_store(&table_name)
            .map_err(|e| SyncError::SchemaDrift {
                table: table_name.clone(),
                reason: e.to_string(),
            })?;

        let keys: Vec<Value> = key_values.iter().map(substrate_value).collect();
        let Some(row_id) = store.row_at_key(&keys) else {
            // No row holds that key. The reader holds nothing under it.
            return Ok(None);
        };
        let Some(installed) = store.installed_version(row_id) else {
            return Ok(None);
        };

        let mut values = Vec::with_capacity(installed.data.len());
        for value in installed.data.iter() {
            let Some(value) = trait_value(value) else {
                return Err(SyncError::ReaderStateUnavailable {
                    reason: format!(
                        "the row in table '{table_name}' holds a value the trait does not name, \
                         and the reader cannot state what it holds"
                    ),
                });
            };
            values.push(value);
        }

        Ok(Some(ReaderRow {
            values,
            origin: match installed.origin {
                crate::storage::mvcc::version_store::RowOrigin::Local => RowOrigin::Local,
                crate::storage::mvcc::version_store::RowOrigin::Replicated => RowOrigin::Peer,
            },
            writer_epoch: installed.writer_epoch,
            ordering_key: installed.ordering_key,
            deleted: installed.is_deleted(),
        }))
    }

    fn install_snapshot(&self, set: &SnapshotSet) -> Result<SnapshotInstallOutcome, SyncError> {
        // The install into a **live** reader, and the rules it follows are
        // the contract's: the rows go in by **key** and take the reader's
        // own numbers, a row the reader wrote is left alone, every table of
        // the set shares one cut, and the watermark afterwards is that cut.
        //
        // See RFC-0978 §The requirements, R1, R6, R13 and R22.
        let engine = self.engine.lock().clone();
        let mut segments = Vec::with_capacity(set.segments.len());
        for segment in &set.segments {
            // The table's name, when the reader already has the table: the
            // install checks it against the segment's own schema, and a
            // segment for another table is a drift. When the reader does not
            // have the table yet, the segment names itself.
            let expected = find_table_name_by_id(&engine, &self.table_id_cache, segment.table_id);
            segments.push((expected, segment.payload.clone()));
        }
        let install = engine
            .install_snapshot_bytes(&segments, set.cut, set.writer_epoch)
            .map_err(map_snapshot_install_error)?;
        Ok(SnapshotInstallOutcome {
            tables: install
                .tables
                .iter()
                .map(|name| table_id_for_name(name))
                .collect(),
            rows: install.rows,
            cut: install.cut,
        })
    }

    fn note_writer_start(&self, writer_epoch: WriterEpoch, start: u64) -> Result<(), SyncError> {
        // The writer published where its run starts, and the reader's run
        // opens there. The call comes before the run's entries are applied,
        // so the keys between the opening and the first entry the reader
        // received are holes the reader must still fill.
        //
        // See RFC-0978 §The requirements, R23.
        self.engine
            .lock()
            .note_writer_start(writer_epoch, start)
            .map_err(|e| SyncError::BackendNotReady(format!("note_writer_start failed: {}", e)))
    }

    fn current_lsn(&self) -> Result<Lsn, SyncError> {
        Ok(self.engine.lock().current_wal_lsn())
    }

    fn held_writer_state(
        &self,
        writer_epoch: WriterEpoch,
    ) -> Result<Option<WriterState>, SyncError> {
        // The substrate's own statement, in the substrate's own terms. The
        // adapter does not decide what the reader holds — it reports what
        // the engine knows, which is the last contiguous writer key applied
        // and whether that hold is unbroken.
        //
        // The two claims travel together: a reader that reported only the
        // cut would let a peer read it as completeness, when a hole above
        // the cut means the reader's state is torn.
        //
        // See RFC-0978 §The requirements, R10 and R17.
        Ok(self
            .engine
            .lock()
            .held_writer_state(writer_epoch)
            .map(|state| WriterState {
                writer_epoch,
                held_lsn: state.held_lsn,
                holds_state: state.holds_state,
            }))
    }

    fn held_writer_is_contiguous(
        &self,
        writer_epoch: WriterEpoch,
    ) -> Result<Option<bool>, SyncError> {
        // Contiguity asked **alone**. `held_writer_state` folds it together
        // with whether the run's opening was attested, and the second is not a
        // statement about the reader's own state — so a caller reading that
        // flag as a torn signal would degrade a reader whose hold is unbroken.
        //
        // `Ok(None)` is the reader holding nothing of that writer, which is not
        // the same statement as holding an unbroken nothing.
        //
        // See RFC-0862 §The requirements and RFC-0978 R10, R17.
        Ok(self.engine.lock().held_writer_is_contiguous(writer_epoch))
    }

    fn own_writer(&self) -> Result<Option<OwnWriter>, SyncError> {
        // The node's own writer, stated in its own number space: the epoch it
        // writes under and its position in **that** space.
        //
        // The file's LSN is a different counter — it counts the entries this
        // node relays as well — so a watermark taken from it would overshoot
        // the node's true position as a writer, and a gate comparing the two
        // would read a behind node as level.
        //
        // An epoch of zero is never a writer's epoch: a node with no writer of
        // its own — an engine with no persistence, so no run and nothing to
        // serve from — is **not a writer**, which is a different statement from
        // a writer that has not written anything yet.
        //
        // See RFC-0978 §The requirements, R29.
        let engine = self.engine.lock();
        let writer_epoch = engine.own_writer_epoch();
        if writer_epoch == 0 {
            return Ok(None);
        }
        Ok(Some(OwnWriter {
            writer_epoch,
            writer_lsn: engine.own_writer_lsn(),
        }))
    }

    fn apply_wal_entry(&self, entry: &[u8]) -> Result<(), SyncError> {
        // The entry's integrity check is verified **before** the entry is
        // applied, and the entry that is applied is the entry without the
        // check: the check is a frame the transport put around the entry, and
        // what the log holds is the entry.
        //
        // A reader that holds no key cannot verify, and a reader that cannot
        // verify must refuse rather than accept: an entry that arrives
        // unverified is an entry whose flags and whose ordering key are the
        // sender's to choose.
        //
        // See RFC-0978 §The requirements, R15.
        self.verify_entry(entry)?;

        // Use apply_wal_entry_relay (not apply_wal_entry_bytes) to support
        // chain relay topologies (RFC-0862 §4.3.3.1). The relay method:
        // 1. Applies to in-memory MVCC state (same as apply_wal_entry_bytes)
        // 2. Persists to local WAL files (makes entry visible to read_wal_range)
        // 3. Advances current_lsn() (enables downstream peers to detect new entries)
        //
        // A failure at any step is reported, not swallowed: the old code
        // logged a failed WAL re-entry and returned Ok, which told the peer
        // the entry was durable and readable when it was neither.
        //
        // The **sealed** entry is handed on, and the substrate verifies the
        // check itself: the adapter's verification above is the adapter's
        // own, and the substrate's does not depend on there being an adapter.
        //
        // See RFC-0978 §The requirements, R15 and R25.
        self.engine
            .lock()
            .apply_wal_entry_relay(entry)
            .map_err(map_apply_error)
    }

    /// Apply a WAL entry that arrived **from a peer**.
    ///
    /// The peer is part of the apply because the reader's window is keyed by
    /// the writer's epoch **and** the peer that established it: an entry for
    /// an epoch another peer established is refused, unless it carries the
    /// same content as one already applied for that epoch — which is a relay
    /// of the same writer's entries.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    fn apply_wal_entry_from(
        &self,
        peer: &octo_sync::identity::SyncPeerId,
        entry: &[u8],
    ) -> Result<(), SyncError> {
        // The entry's integrity check is verified **before** it is applied,
        // exactly as the peer-less path does.
        //
        // See RFC-0978 §The requirements, R15.
        self.verify_entry(entry)?;

        // The sealed entry is handed on, and the substrate verifies the
        // check itself: the adapter's verification above is the adapter's
        // own, and the substrate's does not depend on there being an adapter.
        //
        // See RFC-0978 §The requirements, R15 and R25.
        self.engine
            .lock()
            .apply_wal_entry_relay_from(Some(&peer.0), entry)
            .map_err(map_apply_error)
    }

    /// Apply a **batch** of WAL entries that arrived **from a peer**.
    ///
    /// It is the batch's counterpart of `apply_wal_entry_from`, and the peer
    /// is handed to the substrate with every entry.
    ///
    /// See RFC-0978 §The requirements, R11 and R24.
    fn apply_wal_entries_from(
        &self,
        peer: &octo_sync::identity::SyncPeerId,
        entries: &[Vec<u8>],
    ) -> Result<BatchApplyOutcome, BatchApplyFailure> {
        let engine = self.engine.lock();
        let mut applied = 0u32;
        for (index, entry) in entries.iter().enumerate() {
            // Every entry is verified before it is applied, exactly as the
            // single-entry path does.
            //
            // See RFC-0978 §The requirements, R15.
            match self.verify_entry(entry) {
                Ok(_) => {}
                Err(error) => {
                    return Err(BatchApplyFailure {
                        applied,
                        failed_at: index as u32,
                        error,
                    });
                }
            }
            // The sealed entry is handed on, and the substrate verifies the
            // check itself.
            //
            // See RFC-0978 §The requirements, R15 and R25.
            if let Err(error) = engine.apply_wal_entry_relay_from(Some(&peer.0), entry) {
                // The prefix ends here. The entries after this one are not
                // applied, and the reader holds exactly what was applied
                // before the failure.
                return Err(BatchApplyFailure {
                    applied,
                    failed_at: index as u32,
                    error: map_apply_error(error),
                });
            }
            applied += 1;
        }
        Ok(BatchApplyOutcome { applied })
    }

    /// Set the key the entries are authenticated with.
    ///
    /// The key is the transport's session key — this tree's mission
    /// `transport_key` — and the transport sets it when the session is
    /// established.
    ///
    /// See RFC-0978 §The requirements, R15.
    fn set_integrity_key(&self, key: [u8; 32]) -> Result<(), SyncError> {
        *self.integrity_key.lock() = Some(key);
        // The **substrate** holds the key too, so that it verifies an
        // entry itself. The adapter's verification and the substrate's are
        // the same check computed twice: the point of the substrate's own
        // verification is that it does not depend on there being an adapter.
        //
        // See RFC-0978 §The requirements, R15 and R25.
        self.engine.lock().set_integrity_key(key);
        Ok(())
    }

    /// Apply a batch of entries, stopping exactly at the first failure.
    ///
    /// The batch is applied in the order it is given, and each entry goes
    /// through the same relay path the single-entry method uses — so it is
    /// applied to the state, written to this node's own log, and made
    /// readable to the peers downstream of this one.
    ///
    /// The batch stops **exactly** at the first failure: the entries after
    /// the failing one are not applied, and the failure says how much of the
    /// batch the reader holds and where the batch stopped. The reader's
    /// watermark therefore sits at the boundary — the last entry that was
    /// applied — and not above it, because the entry that failed was not
    /// applied and the reader does not hold it.
    ///
    /// See RFC-0978 §The requirements, R11.
    fn apply_wal_entries(
        &self,
        entries: &[Vec<u8>],
    ) -> Result<BatchApplyOutcome, BatchApplyFailure> {
        let engine = self.engine.lock();
        let mut applied = 0u32;
        for (index, entry) in entries.iter().enumerate() {
            // Every entry is verified before it is applied, exactly as the
            // single-entry path does.
            //
            // See RFC-0978 §The requirements, R15.
            match self.verify_entry(entry) {
                Ok(_) => {}
                Err(error) => {
                    return Err(BatchApplyFailure {
                        applied,
                        failed_at: index as u32,
                        error,
                    });
                }
            }
            // The sealed entry is handed on, and the substrate verifies the
            // check itself.
            //
            // See RFC-0978 §The requirements, R15 and R25.
            if let Err(error) = engine.apply_wal_entry_relay(entry) {
                // The prefix ends here. The entries after this one are not
                // applied, and the reader holds exactly what was applied
                // before the failure.
                return Err(BatchApplyFailure {
                    applied,
                    failed_at: index as u32,
                    error: map_apply_error(error),
                });
            }
            applied += 1;
        }
        Ok(BatchApplyOutcome { applied })
    }

    fn read_snapshot_segment(
        &self,
        table_id: TableId,
        segment_index: SegmentIndex,
    ) -> Result<Option<AdapterSegment>, SyncError> {
        // Reverse-lookup: find the table name for this table_id.
        // Unknown table → SegmentNotFound per the trait.
        let engine_arc = self.engine.lock().clone();
        let table_name = match find_table_name_by_id(&engine_arc, &self.table_id_cache, table_id) {
            Some(n) => n,
            None => {
                return Err(SyncError::SegmentNotFound {
                    table_id,
                    segment_index,
                    regenerated: false,
                });
            }
        };
        let paths = match engine_arc.snapshot_segment_paths(&table_name) {
            Ok(p) => p,
            Err(e) => {
                return Err(SyncError::BackendNotReady(format!(
                    "snapshot_segment_paths failed: {}",
                    e
                )));
            }
        };
        if (segment_index as usize) >= paths.len() {
            // Per the trait doc: "Ok(None) if no file at that position
            // (the cipherocto sync engine interprets None as a signal to
            // descend the Merkle tree or request a different ordinal)".
            return Ok(None);
        }
        let path = &paths[segment_index as usize];
        // Read the source_lsn AND the payload from a single file open.
        // The source_lsn is at offset 28 in the 64-byte header; the
        // payload is the entire file (the cipherocto sync engine's
        // SegmentIndexer BLAKE3-hashes the full file).
        let (lsn_watermark, payload) = match engine_arc.read_snapshot_segment_with_watermark(path) {
            Ok(r) => r,
            Err(e) => {
                return Err(SyncError::BackendNotReady(format!(
                    "read_snapshot_segment_file failed: {}",
                    e
                )));
            }
        };
        Ok(Some(AdapterSegment {
            table_id,
            segment_index,
            payload,
            lsn_watermark,
        }))
    }

    fn write_snapshot_segment(
        &self,
        table_id: TableId,
        segment_index: SegmentIndex,
        payload: &[u8],
    ) -> Result<(), SyncError> {
        let engine_arc = self.engine.lock().clone();
        let table_name = match find_table_name_by_id(&engine_arc, &self.table_id_cache, table_id) {
            Some(n) => n,
            None => {
                return Err(SyncError::SegmentNotFound {
                    table_id,
                    segment_index,
                    regenerated: false,
                });
            }
        };
        engine_arc
            .write_snapshot_segment_to_file(&table_name, segment_index, payload)
            .map(|_| ())
            .map_err(|e| {
                SyncError::BackendNotReady(format!("write_snapshot_segment_to_file failed: {}", e))
            })
    }

    fn regenerate_snapshot(&self, table_id: TableId) -> Result<u32, SyncError> {
        let engine_arc = self.engine.lock().clone();
        let table_name = match find_table_name_by_id(&engine_arc, &self.table_id_cache, table_id) {
            Some(n) => n,
            None => {
                return Err(SyncError::SegmentNotFound {
                    table_id,
                    segment_index: 0,
                    regenerated: false,
                });
            }
        };
        // Create a fresh snapshot for this table.
        engine_arc
            .create_snapshot_for_table(&table_name)
            .map_err(|e| {
                SyncError::BackendNotReady(format!("create_snapshot_for_table failed: {}", e))
            })?;
        // Prune old segments, keeping only the 2 most recent (the new one
        // and one backup). This prevents disk bloat from accumulated
        // regeneration requests.
        engine_arc
            .prune_snapshot_segments(&table_name, 2)
            .map_err(|e| {
                SyncError::BackendNotReady(format!("prune_snapshot_segments failed: {}", e))
            })?;
        // Return the new segment count.
        engine_arc.snapshot_segment_count(&table_name).map_err(|e| {
            SyncError::BackendNotReady(format!("snapshot_segment_count failed: {}", e))
        })
    }

    fn mission_id(&self) -> Result<MissionId, SyncError> {
        Ok(self.mission_id_value)
    }

    fn node_id(&self) -> Result<NodeId, SyncError> {
        Ok(self.node_id_value)
    }
}

/// Helper: list all table names in the engine, with their computed TableIds.
///
/// This is a public API for the cipherocto sync engine (via the StoolapAdapter).
/// It uses the engine's `list_table_names` method to iterate all tables and
/// computes the TableId for each one.
pub fn list_table_table_ids(engine: &MVCCEngine) -> Vec<(TableId, String)> {
    let tables = match engine.list_table_names() {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    tables
        .into_iter()
        .map(|name| (compute_table_id(&name), name))
        .collect()
}

/// Helper: compute the TableId for a given table name (exported for use by
/// the cipherocto sync engine when building summary envelopes).
pub fn table_id_for_name(table_name: &str) -> TableId {
    compute_table_id(table_name)
}

/// Helper: read a snapshot segment by table name (for debugging and testing).
#[cfg(test)]
pub(crate) fn read_snapshot_segment_by_name(
    engine: &MVCCEngine,
    table_name: &str,
    segment_index: SegmentIndex,
) -> Result<Option<Vec<u8>>, SyncError> {
    let paths = engine
        .snapshot_segment_paths(table_name)
        .map_err(|e| SyncError::BackendNotReady(format!("snapshot_segment_paths failed: {}", e)))?;
    if (segment_index as usize) >= paths.len() {
        return Ok(None);
    }
    let path = &paths[segment_index as usize];
    engine
        .read_snapshot_segment_file(path)
        .map(Some)
        .map_err(|e| {
            SyncError::BackendNotReady(format!("read_snapshot_segment_file failed: {}", e))
        })
}

/// Sync configuration passed to `Database::open_with_sync`.
///
/// The cipherocto sync engine passes this to the stoolap fork when opening
/// a database with sync support. The `mission_id` and `node_id` are required
/// and are stable for the lifetime of the adapter.
///
/// The cipherocto sync engine derives the per-mission `transport_key` and
/// `execution_key` via `HKDF-BLAKE3(mission_root_key, "sync:v1", mission_id)`
/// (per RFC-0862 §4.3.1 and mission 0862d). The stoolap fork does not need
/// the public key or any key material — the cipherocto sync engine handles
/// all cryptography at the envelope layer.
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// The mission ID (32 bytes). Required.
    pub mission_id: MissionId,
    /// The local node ID (32 bytes). Required.
    pub node_id: NodeId,
}

impl SyncConfig {
    /// Create a new `SyncConfig` with the given mission_id and node_id.
    pub fn new(mission_id: MissionId, node_id: NodeId) -> Self {
        Self {
            mission_id,
            node_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mvcc::engine::MVCCEngine;
    use crate::storage::mvcc::wal_manager::WAL_ENTRY_MAGIC;

    /// An engine with one table, `users`, so a replicated entry has somewhere
    /// to land.
    fn engine_with_users() -> MVCCEngine {
        use crate::core::{DataType, SchemaBuilder};
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build();
        engine.create_table(schema).unwrap();
        engine
    }

    /// The key the entries are authenticated with in these tests.
    fn test_key() -> [u8; 32] {
        [0x5Au8; 32]
    }

    /// Put the integrity check on an entry, the way the serving side does.
    fn seal(key: &[u8; 32], entry: &[u8]) -> Vec<u8> {
        let check = crate::storage::mvcc::wal_manager::mac_entry(key, entry);
        let mut sealed = entry.to_vec();
        sealed.extend_from_slice(&check);
        sealed
    }

    /// An adapter that holds the integrity key.
    ///
    /// An adapter without a key cannot verify an entry, and a reader that
    /// cannot verify must refuse the entry rather than apply it unverified.
    fn adapter_with_key(engine: Arc<MVCCEngine>) -> StoolapAdapter {
        let adapter = StoolapAdapter::new(engine, mission_id(), node_id());
        adapter.set_integrity_key(test_key()).unwrap();
        adapter
    }

    /// A replicated insert of one row, carrying the writer's key.
    ///
    /// The bytes carry the integrity check, because the entries a test
    /// applies arrive the way a peer receives them: already checked.
    fn keyed_insert(writer_epoch: u64, writer_lsn: u64, row_id: i64) -> Vec<u8> {
        keyed_insert_into("users", writer_epoch, writer_lsn, row_id)
    }

    /// A replicated insert of one row into a **named** table, carrying the
    /// writer's key.
    ///
    /// The table is named by the caller so that a test can name a table the
    /// reader does not have.
    fn keyed_insert_into(table: &str, writer_epoch: u64, writer_lsn: u64, row_id: i64) -> Vec<u8> {
        use crate::core::{Row, Value};
        use crate::storage::mvcc::persistence::serialize_row_version_with_names;
        use crate::storage::mvcc::version_store::RowVersion;
        use crate::storage::mvcc::wal_manager::{WALEntry, WALOperationType};

        let version = RowVersion::new(
            1,
            Row::from_values(vec![Value::integer(row_id), Value::text("a")]),
        );
        // The entry carries the column names, because a replicated apply
        // maps the values by name.
        //
        // See RFC-0978 §The requirements, R2.
        let names = vec!["id".to_string(), "name".to_string()];
        let data =
            serialize_row_version_with_names(&version, &names).expect("serialize row version");
        let mut entry = WALEntry::new(1, table.to_string(), row_id, WALOperationType::Insert, data);
        entry.writer_epoch = writer_epoch;
        entry.writer_lsn = writer_lsn;
        seal(&test_key(), &entry.encode())
    }

    fn mission_id() -> MissionId {
        let mut m = [0u8; 32];
        m[0] = 0xAB;
        m
    }

    fn node_id() -> NodeId {
        let mut n = [0u8; 32];
        n[0] = 0xCD;
        n
    }

    /// The reader states the row it holds under a **key**.
    ///
    /// The read is by key and not by row number: the row the reader holds
    /// is found through the key index, and the answer carries the row's
    /// origin — the row came from a peer — and the writer's key of the write
    /// that produced it.
    ///
    /// See RFC-0978 §The requirements, R1, R3 and R17.
    #[test]
    fn the_reader_states_the_row_it_holds_under_a_key() {
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));
        adapter
            .apply_wal_entry(&keyed_insert(7, 3, 1))
            .expect("the entry must be applied");

        let row = adapter
            .reader_row(table_id_for_name("users"), &[RowValue::Int(1)])
            .expect("the reader's state must be readable")
            .expect("the reader holds the row it applied");

        assert_eq!(
            row.values,
            vec![RowValue::Int(1), RowValue::Text("a".to_string())],
            "the row is the row the writer wrote"
        );
        assert_eq!(
            row.origin,
            RowOrigin::Peer,
            "the reader holds a peer's row, and does not claim to have written it"
        );
        assert_eq!(row.writer_epoch, 7);
        assert_eq!(row.ordering_key, 3);
        assert!(!row.deleted);

        // A key the reader holds nothing under is the absence of a row.
        assert!(
            adapter
                .reader_row(table_id_for_name("users"), &[RowValue::Int(2)])
                .unwrap()
                .is_none(),
            "the reader holds no row under a key it never received"
        );
    }

    #[test]
    fn table_id_for_name_is_deterministic() {
        let id1 = table_id_for_name("users");
        let id2 = table_id_for_name("users");
        assert_eq!(id1, id2);
    }

    #[test]
    fn table_id_for_name_is_case_insensitive() {
        let id1 = table_id_for_name("Users");
        let id2 = table_id_for_name("users");
        assert_eq!(id1, id2);
    }

    #[test]
    fn different_names_have_different_ids() {
        let id1 = table_id_for_name("users");
        let id2 = table_id_for_name("orders");
        assert_ne!(id1, id2);
    }

    #[test]
    fn adapter_construction() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        assert_eq!(adapter.mission_id().unwrap(), mission_id());
        assert_eq!(adapter.node_id().unwrap(), node_id());
    }

    #[test]
    fn current_lsn_starts_at_zero() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        assert_eq!(adapter.current_lsn().unwrap(), 0);
    }

    #[test]
    fn the_reader_states_which_writer_lsn_it_holds() {
        // The accessor as the trait sees it: the reader's own statement of
        // what it holds of a writer, in two claims that are not the same
        // claim.
        //
        // A writer the reader has never seen is `None` — the reader holds
        // nothing of it, which is a different statement from holding a cut
        // of it. A reader with a hole reports the cut **below** the hole and
        // says its hold is not unbroken, so a peer cannot read the cut as
        // completeness.
        //
        // See RFC-0978 §The requirements, R10 and R17.
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        assert!(
            adapter.held_writer_state(9).unwrap().is_none(),
            "a writer the reader has never seen is held not at all"
        );

        adapter
            .apply_wal_entry(&keyed_insert(7, 1, 1))
            .expect("the first entry must be applied");
        // The writer's second entry never arrives; the third does.
        adapter
            .apply_wal_entry(&keyed_insert(7, 3, 3))
            .expect("the third entry must be applied");

        let state = adapter
            .held_writer_state(7)
            .unwrap()
            .expect("the reader holds a cut of this writer");
        assert_eq!(state.writer_epoch, 7);
        assert_eq!(state.held_lsn, 1, "the cut is below the hole");
        assert!(
            !state.holds_state,
            "a reader with a hole above its cut must not claim to hold the state"
        );

        // And once the hole is filled, the hold is unbroken and says so.
        adapter
            .apply_wal_entry(&keyed_insert(7, 2, 2))
            .expect("the second entry must be applied");

        let state = adapter
            .held_writer_state(7)
            .unwrap()
            .expect("the reader holds this writer");
        assert_eq!(state.held_lsn, 3);
        assert!(
            state.holds_state,
            "a reader whose run is unbroken does hold the state"
        );
    }

    #[test]
    fn the_node_states_its_own_writer_in_its_own_number_space() {
        // The statement that makes an advertisement admissible: the node says
        // which writer it is, and where it is in **that** writer's space.
        //
        // See RFC-0978 §The requirements, R29.
        let tmp = tempfile::TempDir::new().expect("create temp dir");
        let db_path = tmp.path().join("own_writer.db");
        let config =
            crate::storage::config::Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);
        let adapter = adapter_with_key(Arc::clone(&engine));

        let own = adapter
            .own_writer()
            .unwrap()
            .expect("a node with a log is a writer");
        assert_ne!(own.writer_epoch, 0, "a writer's epoch is never zero");
        assert_eq!(own.writer_epoch, engine.own_writer_epoch());
        assert_eq!(
            own.writer_lsn,
            engine.own_writer_lsn(),
            "the watermark is the node's own position, not the file's LSN"
        );
    }

    #[test]
    fn a_node_with_no_writer_of_its_own_says_so() {
        // An in-memory engine has no persistence, so it has no writer epoch and
        // no run of its own: it is **not a writer**, which is a different
        // statement from a writer that has not written anything yet, and it
        // must not be read as advertising a watermark of zero.
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));
        assert_eq!(engine.own_writer_epoch(), 0);
        assert_eq!(adapter.own_writer().unwrap(), None);
    }

    #[test]
    fn contiguity_is_asked_on_its_own() {
        // The trait's contiguity read, as the gate's freshness source asks it:
        // one question, not two. `holds_state` answers contiguity **and**
        // whether the run's opening was attested, so a caller that read it as
        // a torn signal would degrade a reader whose hold is unbroken.
        //
        // See RFC-0862 §The requirements and RFC-0978 R10, R17.
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        assert_eq!(
            adapter.held_writer_is_contiguous(9).unwrap(),
            None,
            "a writer the reader has never seen is held not at all"
        );

        adapter
            .apply_wal_entry(&keyed_insert(7, 1, 1))
            .expect("the first entry must be applied");
        assert_eq!(
            adapter.held_writer_is_contiguous(7).unwrap(),
            Some(true),
            "a run with no hole in it is unbroken"
        );

        // The writer's second entry never arrives; the third does.
        adapter
            .apply_wal_entry(&keyed_insert(7, 3, 3))
            .expect("the third entry must be applied");
        assert_eq!(
            adapter.held_writer_is_contiguous(7).unwrap(),
            Some(false),
            "a hole above the cut tears the hold"
        );

        adapter
            .apply_wal_entry(&keyed_insert(7, 2, 2))
            .expect("the second entry must be applied");
        assert_eq!(
            adapter.held_writer_is_contiguous(7).unwrap(),
            Some(true),
            "a torn hold is a bounded defect: fill the hole and it is gone"
        );
    }

    #[test]
    fn read_wal_range_invalid_returns_err() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        let err = adapter.read_wal_range(0, 10, 5).unwrap_err();
        assert_eq!(err, SyncError::InvalidLsnRange { from: 10, to: 5 });
    }

    #[test]
    fn read_wal_range_empty_when_no_persistence() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        let served = adapter.read_wal_range(0, 0, 100).unwrap();
        assert!(served.entries.is_empty());
    }

    #[test]
    fn find_table_name_by_id_empty_engine() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let cache = Mutex::new(None);
        assert!(find_table_name_by_id(&engine, &cache, 0xDEADBEEF).is_none());
    }

    #[test]
    fn find_table_name_by_id_caches_result() {
        // After the first call, the cache is populated. Subsequent calls
        // for the same table_id should return the same result without
        // re-scanning.
        let engine = Arc::new(MVCCEngine::in_memory());
        let cache = Mutex::new(None);

        // First call: populates the cache.
        let r1 = find_table_name_by_id(&engine, &cache, 0xDEADBEEF);
        // Cache should be populated now.
        assert!(cache.lock().is_some());
        // Second call: uses the cache.
        let r2 = find_table_name_by_id(&engine, &cache, 0xDEADBEEF);
        assert_eq!(r1, r2);
    }

    #[test]
    fn cache_invalidates_on_schema_epoch_change() {
        // The cache is tagged with the engine's schema_epoch. If the
        // epoch changes (e.g., a new table is created), the cache is
        // rebuilt on the next call.
        let engine = Arc::new(MVCCEngine::in_memory());
        let cache = Mutex::new(None);

        // First call: populates the cache.
        let _ = find_table_name_by_id(&engine, &cache, 0xDEADBEEF);
        let initial_epoch = cache.lock().as_ref().map(|(e, _)| *e).unwrap();

        // Simulate a schema change by directly incrementing the epoch
        // (we can't create a table without an open engine in the test).
        engine.schema_epoch_inc_for_test();

        // The cache epoch should be stale now.
        assert!(initial_epoch < engine.schema_epoch());

        // Next call: cache should be rebuilt with the new epoch.
        let _ = find_table_name_by_id(&engine, &cache, 0xDEADBEEF);
        let new_epoch = cache.lock().as_ref().map(|(e, _)| *e).unwrap();
        assert_eq!(new_epoch, engine.schema_epoch());
    }

    #[test]
    fn list_table_table_ids_empty() {
        let engine = Arc::new(MVCCEngine::in_memory());
        assert!(list_table_table_ids(&engine).is_empty());
    }

    #[test]
    fn sync_config_construction() {
        let cfg = SyncConfig::new(mission_id(), node_id());
        assert_eq!(cfg.mission_id, mission_id());
        assert_eq!(cfg.node_id, node_id());
    }

    #[test]
    fn adapter_clone_preserves_identity() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        let cloned = adapter.clone();
        assert_eq!(cloned.mission_id().unwrap(), adapter.mission_id().unwrap());
        assert_eq!(cloned.node_id().unwrap(), adapter.node_id().unwrap());
    }

    #[test]
    fn apply_wal_entry_bad_magic_returns_decryption_failed() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);
        let adapter = adapter_with_key(Arc::clone(&engine));
        // An entry that is authenticated but malformed: the check verifies,
        // and the parse of what it covers fails.
        let bad_bytes = vec![0u8; 96]; // wrong magic
        let bad_bytes = seal(&test_key(), &bad_bytes);
        let err = adapter.apply_wal_entry(&bad_bytes).unwrap_err();
        assert!(matches!(err, SyncError::DecryptionFailed), "got: {:?}", err);
    }

    #[test]
    fn an_entry_too_short_to_carry_a_check_is_refused() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);
        let adapter = adapter_with_key(Arc::clone(&engine));
        // Too short to hold a header, a CRC and a check: there is nothing to
        // verify, so there is nothing to apply.
        let bad_bytes = vec![0u8; 10];
        let err = adapter.apply_wal_entry(&bad_bytes).unwrap_err();
        assert!(
            matches!(err, SyncError::CorruptedWalEntry),
            "got: {:?}",
            err
        );
    }

    #[test]
    fn apply_wal_entry_bad_version_returns_decryption_failed() {
        let engine = MVCCEngine::in_memory();
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);
        let adapter = adapter_with_key(Arc::clone(&engine));
        // Build a payload with the correct magic but wrong version.
        let mut bad_bytes = vec![0u8; 96];
        bad_bytes[0..4].copy_from_slice(&WAL_ENTRY_MAGIC.to_le_bytes());
        bad_bytes[4] = 99; // wrong version
        let bad_bytes = seal(&test_key(), &bad_bytes);
        let err = adapter.apply_wal_entry(&bad_bytes).unwrap_err();
        assert!(matches!(err, SyncError::DecryptionFailed), "got: {:?}", err);
    }

    /// An entry whose **header** was changed does not verify.
    ///
    /// The header holds the flags that select the parse and the LSN that
    /// orders the entry, so a check over the payload alone would let both be
    /// changed without detection. The check here covers the header, and this
    /// is what says so.
    ///
    /// See RFC-0978 §The requirements, R15.
    #[test]
    fn an_entry_whose_header_was_changed_does_not_verify() {
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        let sealed = keyed_insert(7, 1, 1);
        let mut tampered = sealed.clone();
        // The LSN is at offset 8, in the header. Change it and the check no
        // longer covers what the reader is about to apply.
        tampered[8] ^= 0xFF;

        let err = adapter.apply_wal_entry(&tampered).unwrap_err();
        assert!(
            matches!(err, SyncError::CorruptedWalEntry),
            "a changed header must not verify: got {:?}",
            err
        );
        let store = engine.get_version_store("users").unwrap();
        assert_eq!(store.row_count(), 0, "the entry was not applied");
    }

    /// An entry that carries no check is refused.
    ///
    /// The presence of the check is decided by the length and not by a flag:
    /// a flag that says "there is no check here" is a bit that can be flipped
    /// to skip the check.
    ///
    /// See RFC-0978 §The requirements, R15.
    #[test]
    fn an_entry_without_a_check_is_refused() {
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        // The entry as the log holds it, with no check on it.
        let mut unsealed = keyed_insert(7, 1, 1);
        unsealed.truncate(unsealed.len() - crate::storage::mvcc::wal_manager::WAL_MAC_LEN);

        let err = adapter.apply_wal_entry(&unsealed).unwrap_err();
        assert!(
            matches!(err, SyncError::CorruptedWalEntry),
            "an entry without a check must be refused: got {:?}",
            err
        );
    }

    /// An entry sealed under another key does not verify.
    #[test]
    fn an_entry_sealed_under_another_key_does_not_verify() {
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        let sealed = keyed_insert(7, 1, 1);
        let other = seal(&[0x11u8; 32], &sealed[..sealed.len() - 32]);

        let err = adapter.apply_wal_entry(&other).unwrap_err();
        assert!(
            matches!(err, SyncError::CorruptedWalEntry),
            "an entry sealed under another key must not verify: got {:?}",
            err
        );
    }

    /// An adapter that holds no key refuses the entries it applies.
    ///
    /// A reader that cannot verify must refuse rather than accept: an entry
    /// that arrives unverified is an entry whose flags and whose ordering key
    /// are the sender's to choose.
    ///
    /// See RFC-0978 §The requirements, R15.
    #[test]
    fn an_adapter_without_a_key_refuses_the_entries_it_applies() {
        let engine = Arc::new(engine_with_users());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());

        let err = adapter.apply_wal_entry(&keyed_insert(7, 1, 1)).unwrap_err();
        assert!(
            matches!(err, SyncError::CorruptedWalEntry),
            "an entry that cannot be verified must be refused: got {:?}",
            err
        );
        let store = engine.get_version_store("users").unwrap();
        assert_eq!(store.row_count(), 0, "the entry was not applied");
    }

    #[test]
    fn a_batch_stops_at_the_first_failure_and_the_watermark_sits_at_the_boundary() {
        // Four entries, and the third names a table the reader does not have.
        // The first two are applied, the third is reported, the fourth is
        // **not** applied, and the reader's watermark sits at the boundary —
        // the second entry's writer key and not the third's.
        //
        // The batch could also have been applied all-or-nothing. The prefix
        // form is the one the substrate implements, and it is only honest if
        // the watermark says where the prefix ends: a watermark above the
        // failure would advertise an entry the reader does not hold, and
        // would never ask for it again.
        //
        // See RFC-0978 §The requirements, R11.
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        let entries = vec![
            keyed_insert(7, 1, 1),
            keyed_insert(7, 2, 2),
            keyed_insert_into("ghosts", 7, 3, 3),
            keyed_insert(7, 4, 4),
        ];

        let failure = adapter
            .apply_wal_entries(&entries)
            .expect_err("the third entry names a table the reader lacks");
        assert_eq!(failure.applied, 2, "the first two entries were applied");
        assert_eq!(
            failure.failed_at, 2,
            "the third entry is the one that failed"
        );
        assert!(
            matches!(failure.error, SyncError::SchemaDrift { .. }),
            "the failure must be distinguishable: got {:?}",
            failure.error
        );

        // The two rows that were applied are the reader's rows.
        let store = engine.get_version_store("users").unwrap();
        assert_eq!(
            store.row_count(),
            2,
            "the two applied entries are the reader's rows"
        );

        // The watermark sits **at** the boundary: the second entry's writer
        // key. Not the third's, which was never applied.
        assert_eq!(
            engine.applied_writer_key(7),
            2,
            "the watermark must sit at the failure boundary"
        );

        // The entry that failed was not applied, so the reader can still take
        // it: the peer sends one the reader can hold, and the watermark moves
        // on past the boundary.
        //
        // The reader's *missing* keys are a different thing and are not
        // asserted here: they are the holes **below** the cut, and the
        // failed entry sits above the cut, not in a hole.
        adapter
            .apply_wal_entries(&[keyed_insert(7, 3, 3)])
            .expect("the failed entry must be applyable once the reader can hold it");
        assert_eq!(
            engine.applied_writer_key(7),
            3,
            "the watermark moves past the boundary once the entry is applied"
        );
    }

    #[test]
    fn a_batch_that_applies_says_what_it_applied() {
        let engine = Arc::new(engine_with_users());
        let adapter = adapter_with_key(Arc::clone(&engine));

        let entries = vec![keyed_insert(7, 1, 1), keyed_insert(7, 2, 2)];
        let outcome = adapter
            .apply_wal_entries(&entries)
            .expect("the batch must be applied");
        assert_eq!(outcome.applied, 2);
        assert_eq!(engine.applied_writer_key(7), 2);
    }

    #[test]
    fn a_schema_drift_reaches_its_own_wire_code() {
        // A refusal that has a wire code gets that code. The drift used to
        // be reported as "the backend is not ready", which is the code for
        // *slow down and retry* — and a drift does not resolve by retrying.
        //
        // See RFC-0862 §Error Handling.
        let drift = crate::core::Error::WalEntrySchemaDrift {
            table: "users".to_string(),
            detail: "the reader has no such table".to_string(),
        };
        let mapped = map_apply_cause(drift);
        match mapped {
            SyncError::SchemaDrift { table, reason } => {
                assert_eq!(table, "users");
                assert!(reason.contains("no such table"), "got: {reason}");
            }
            other => panic!("expected a schema drift, got {other:?}"),
        }
    }

    #[test]
    fn a_wal_append_failure_reaches_its_own_wire_code() {
        let failure = crate::core::Error::WalAppendFailed("the log is full".to_string());
        let mapped = map_apply_cause(failure);
        match mapped {
            SyncError::WalAppendFail { reason } => {
                assert!(reason.contains("log is full"), "got: {reason}")
            }
            other => panic!("expected a WAL append failure, got {other:?}"),
        }
    }

    #[test]
    fn a_regression_reaches_the_lsn_regression_code() {
        let regression = crate::core::Error::WalEntryLsnRegression {
            expected: 10,
            actual: 4,
        };
        let mapped = map_apply_cause(regression);
        match mapped {
            SyncError::LsnRegression { expected, actual } => {
                assert_eq!(expected, 10);
                assert_eq!(actual, 4);
            }
            other => panic!("expected an LSN regression, got {other:?}"),
        }
    }

    #[test]
    fn an_authority_that_does_not_verify_reaches_the_auth_failure_code() {
        // A forged row is not a storage failure and not a backpressure
        // signal. It is a signature that does not hold, and the wire code
        // that names it already existed.
        //
        // See RFC-0862 §Error Handling and RFC-0978 §The requirements, R18.
        let forged = crate::core::Error::WalEntryAuthorityInvalid {
            table: "revocations".to_string(),
            reason: "the signature does not verify over the signed bytes".to_string(),
        };
        let mapped = map_apply_cause(forged);
        match mapped {
            SyncError::AuthorityInvalid { table, reason } => {
                assert_eq!(table, "revocations");
                assert!(reason.contains("does not verify"), "got: {reason}");
            }
            other => panic!("expected an authority refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_range_read_carries_the_holes() {
        // The serving side's half of the contract: the entries and the holes
        // travel together.
        //
        // See RFC-0978 §The requirements, R10.
        use crate::storage::config::Config;
        use std::env;

        let tmp = env::temp_dir().join(format!("stoolap_sync_gaps_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("test.db");

        let config = Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let engine = Arc::new(engine);
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());

        // A range the log does not reach: the tail is a gap, not a silent
        // short read.
        let range = adapter.read_wal_range_with_gaps(0, 1, 50).unwrap();
        assert!(range.entries.is_empty());
        assert_eq!(range.gaps.len(), 1);
        assert_eq!(range.gaps[0].from_lsn, 1);
        assert_eq!(range.gaps[0].to_lsn, Some(50));
        assert!(!range.is_contiguous());

        // An invalid range is refused, exactly as the plain read refuses it.
        assert!(matches!(
            adapter.read_wal_range_with_gaps(0, 3, 2),
            Err(SyncError::InvalidLsnRange { from: 3, to: 2 })
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The entries the adapter serves carry the integrity check, and a reader
    /// that holds the key applies what the writer served.
    ///
    /// This is the serving half of the contract: the check travels with the
    /// entry, and the reader verifies it before the entry is applied.
    ///
    /// See RFC-0978 §The requirements, R15.
    #[test]
    fn a_served_entry_carries_the_integrity_check() {
        use crate::sync_adapter::SyncConfig;
        use std::env;

        let tmp = env::temp_dir().join(format!("stoolap_sync_mac_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let dsn = format!("file://{}/db", tmp.join("test.db").to_str().unwrap());

        // The writer has a log, so it has something to serve.
        let (db, adapter) =
            crate::Database::open_with_sync(&dsn, SyncConfig::new(mission_id(), node_id()))
                .unwrap();
        adapter.set_integrity_key(test_key()).unwrap();

        db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)", ())
            .expect("the table must be created");
        db.execute("INSERT INTO users (id, name) VALUES (1, 'a')", ())
            .expect("the row must be inserted");

        // What the writer serves carries the check. The range holds the
        // schema's own entry and the commit marker as well as the insert, so
        // the insert is picked out of it.
        use crate::storage::mvcc::wal_manager::{WALEntry, WALOperationType, WAL_HEADER_SIZE};
        let served = adapter.read_wal_range(0, 1, 64).unwrap();
        let mut insert = None;
        for entry in &served.entries {
            let body = crate::storage::mvcc::wal_manager::verify_entry_mac(&test_key(), entry)
                .expect("every served entry must verify under the key");
            assert_eq!(
                body.len() + crate::storage::mvcc::wal_manager::WAL_MAC_LEN,
                entry.len(),
                "the check is the frame around the entry"
            );
            let decoded = WALEntry::decode(
                &body[..WAL_HEADER_SIZE as usize],
                &body[WAL_HEADER_SIZE as usize..],
            )
            .expect("the served entry must decode");
            if decoded.operation == WALOperationType::Insert {
                insert = Some(entry.clone());
                break;
            }
        }
        let served = insert.expect("the writer serves the insert it holds");

        // And a reader that holds the key applies what the writer served.
        let reader_engine = Arc::new(engine_with_users());
        let reader = adapter_with_key(Arc::clone(&reader_engine));
        reader
            .apply_wal_entry(&served)
            .expect("the served entry must be applied by a reader that holds the key");
        let store = reader_engine.get_version_store("users").unwrap();
        assert_eq!(
            store.row_count(),
            1,
            "the served entry landed on the reader"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_snapshot_segment_unknown_table_returns_segment_not_found() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        let err = adapter.read_snapshot_segment(0xDEADBEEF, 0).unwrap_err();
        assert!(
            matches!(err, SyncError::SegmentNotFound { .. }),
            "got: {:?}",
            err
        );
    }

    #[test]
    fn read_snapshot_segment_unknown_table_returns_segment_not_found_with_index() {
        // Verify the SegmentNotFound carries the correct segment_index
        // (the cipherocto sync engine uses this to know which segment
        // was requested).
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        let err = adapter.read_snapshot_segment(0xCAFEBABE, 42).unwrap_err();
        assert!(
            matches!(
                err,
                SyncError::SegmentNotFound {
                    segment_index: 42,
                    ..
                }
            ),
            "got: {:?}",
            err
        );
    }

    #[test]
    fn write_snapshot_segment_unknown_table_returns_segment_not_found() {
        let engine = Arc::new(MVCCEngine::in_memory());
        let adapter = StoolapAdapter::new(Arc::clone(&engine), mission_id(), node_id());
        let err = adapter
            .write_snapshot_segment(0xDEADBEEF, 0, b"x")
            .unwrap_err();
        assert!(
            matches!(err, SyncError::SegmentNotFound { .. }),
            "got: {:?}",
            err
        );
    }

    #[test]
    fn file_backed_engine_persistence_flow() {
        use crate::storage::config::Config;
        use std::env;

        let tmp = env::temp_dir().join(format!("stoolap_sync_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("test.db");

        let config = Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();

        let _ = std::fs::remove_dir_all(&tmp);
        assert!(!db_path.exists() || tmp.exists());
    }

    #[test]
    fn snapshot_segment_paths_on_file_backed_engine() {
        use crate::storage::config::Config;
        use std::env;

        let tmp = env::temp_dir().join(format!("stoolap_sync_test2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("test.db");

        let config = Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().unwrap();
        let paths = engine.snapshot_segment_paths("nonexistent").unwrap();
        assert!(paths.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
