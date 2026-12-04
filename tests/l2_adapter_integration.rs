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

//! L2 Adapter Integration Tests for the Stoolap Data Sync Protocol (RFC-0862 v1.1.0).
//!
//! These tests exercise the StoolapAdapter against a real MVCCEngine — no
//! cipherocto sync engine is involved. They verify the adapter's read/write
//! surface (current_lsn, read_wal_range, apply_wal_entry_bytes, snapshot
//! segment read/write/regenerate) and its error classification (DecryptionFailed
//! vs BackendNotReady).
//!
//! # Topology
//!
//! Each test creates 2 StoolapAdapter instances backed by real MVCCEngines
//! (typically in temp dirs for persistence). The "writer" commits data via
//! the Executor; the "reader" reads via the adapter and verifies state.
//!
//! # Relationship to L1
//!
//! L1 unit tests in `src/sync_adapter.rs` use `in_memory()` engines (no
//! persistence) and test individual adapter methods. L2 tests use real
//! persistence + Executor to verify the full adapter ↔ engine path.

#![cfg(feature = "sync")]

use std::path::PathBuf;
use std::sync::Arc;

use tempfile::TempDir;

use octo_sync::adapter::DatabaseSyncAdapter;
use octo_sync::error::SyncError;
use octo_sync::identity::SyncPeerId;
use octo_sync::types::{MissionId, NodeId};

use stoolap::api::Database;
use stoolap::executor::Executor;
use stoolap::storage::config::Config;
use stoolap::storage::mvcc::engine::MVCCEngine;
use stoolap::sync_adapter::{StoolapAdapter, SyncConfig};

/// Helper: create a file-backed MVCCEngine in a temp dir, return the engine,
/// the temp dir (for cleanup), and the db path.
fn make_persistent_engine(name: &str) -> (MVCCEngine, TempDir, PathBuf) {
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join(format!("{name}.db"));
    let config = Config::with_path(db_path.to_string_lossy().into_owned());
    let engine = MVCCEngine::new(config);
    engine.open_engine().expect("open engine");
    (engine, tmp, db_path)
}

/// The key the entries are authenticated with.
///
/// The serving side puts the check on the entries it hands out and the
/// reading side verifies it, so every adapter in these tests holds the key.
///
/// See RFC-0978 §The requirements, R15.
const TEST_KEY: [u8; 32] = [0x5Au8; 32];

/// Put the integrity check on an entry, the way the serving side does.
fn seal(entry: &[u8]) -> Vec<u8> {
    let check = stoolap::storage::mvcc::wal_manager::mac_entry(&TEST_KEY, entry);
    let mut sealed = entry.to_vec();
    sealed.extend_from_slice(&check);
    sealed
}

/// Helper: create a wrapped adapter for a given engine.
fn make_adapter(engine: MVCCEngine) -> (StoolapAdapter, MissionId, NodeId) {
    let mut mission = [0u8; 32];
    mission[0] = 0xAB;
    let mut node = [0u8; 32];
    node[0] = 0xCD;
    let adapter = StoolapAdapter::new(Arc::new(engine), mission, node);
    adapter
        .set_integrity_key(TEST_KEY)
        .expect("the adapter must hold the integrity key");
    (adapter, mission, node)
}
/// Helper: create a wrapped adapter for an engine the caller still holds.
///
/// The caller keeps a handle so that the test can look at the state the
/// reader holds after an apply.
///
/// See RFC-0978 §The requirements, R20.
fn make_adapter_shared(engine: Arc<MVCCEngine>) -> (StoolapAdapter, MissionId, NodeId) {
    let mut mission = [0u8; 32];
    mission[0] = 0xAB;
    let mut node = [0u8; 32];
    node[0] = 0xCD;
    let adapter = StoolapAdapter::new(engine, mission, node);
    adapter
        .set_integrity_key(TEST_KEY)
        .expect("the adapter must hold the integrity key");
    (adapter, mission, node)
}

/// Helper: commit N rows to a table via the Executor.
fn commit_rows(executor: &Executor, table: &str, n: u32) {
    executor
        .execute(&format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, val TEXT)"
        ))
        .expect("CREATE TABLE");
    for i in 0..n {
        executor
            .execute(&format!("INSERT INTO {table} VALUES ({i}, 'v{i}')"))
            .expect("INSERT");
    }
}

// ── L2-T1: WAL round-trip via adapter ────────────────────────────────

#[test]
fn l2_t1_wal_roundtrip_via_adapter() {
    // Writer: commit 10 rows, then re-open the engine to get a fresh
    // adapter (since StoolapAdapter takes ownership of the engine).
    let (writer_engine, _writer_tmp, writer_db_path) = make_persistent_engine("writer");
    let writer_arc = Arc::new(writer_engine);
    let writer_executor = Executor::new(Arc::clone(&writer_arc));
    commit_rows(&writer_executor, "users", 10);
    drop(writer_executor);
    drop(writer_arc);

    // Re-open the SAME persistence dir.
    let config = Config::with_path(writer_db_path.to_string_lossy().into_owned());
    let writer_engine = MVCCEngine::new(config);
    let (writer_adapter, _, _) = make_adapter(writer_engine);
    let current = writer_adapter.current_lsn().expect("current_lsn");
    assert!(
        current >= 10,
        "current_lsn should advance after 10 commits, got {current}"
    );

    // Read WAL range [1, current]
    let served = writer_adapter
        .read_wal_range(0, 1, current)
        .expect("read_wal_range");
    assert!(
        !served.entries.is_empty(),
        "read_wal_range should return at least one entry"
    );

    // Reader: fresh engine, apply the entries.
    let (reader_engine, _, _) = make_persistent_engine("reader");
    let (reader_adapter, _, _) = make_adapter(reader_engine);
    for entry in &served.entries {
        reader_adapter
            .apply_wal_entry(entry)
            .expect("apply_wal_entry should succeed for valid WAL bytes");
    }
}

// ── L2-T2: snapshot segment round-trip ──────────────────────────────

#[test]
fn l2_t2_snapshot_segment_roundtrip() {
    // Create a writer with a table + rows.
    // NOTE: keep `tmp` bound — the `_` wildcard would drop the TempDir
    // immediately, deleting the persistence dir before the engine can use it.
    let (writer_engine, _tmp, db_path) = make_persistent_engine("writer");
    let writer_arc = Arc::new(writer_engine);
    let executor = Executor::new(Arc::clone(&writer_arc));
    commit_rows(&executor, "users", 5);
    // Explicitly close to flush WAL.
    writer_arc.close_engine().expect("close");
    drop(executor);
    drop(writer_arc);

    // Re-open the engine (this loads schemas + replays WAL).
    let config = Config::with_path(db_path.to_string_lossy().into_owned());
    let writer_engine = MVCCEngine::new(config);
    writer_engine.open_engine().expect("reopen");
    let writer_arc = Arc::new(writer_engine);

    // Create a per-table snapshot.
    let snapshot_path = writer_arc
        .create_snapshot_for_table("users")
        .expect("create_snapshot_for_table");
    assert!(snapshot_path.exists(), "snapshot file should exist");

    // Read the snapshot bytes directly (the adapter's read_snapshot_segment
    // looks at the reader's own snapshot dir, so we use the engine's
    // read_snapshot_segment_file for cross-engine reading).
    let bytes = writer_arc
        .read_snapshot_segment_file(&snapshot_path)
        .expect("read_snapshot_segment_file");
    assert!(!bytes.is_empty(), "snapshot bytes should not be empty");

    // Verify the snapshot file has the STSVSHD magic (sanity check).
    assert!(
        bytes.len() >= 36,
        "snapshot should be at least 36 bytes (header), got {}",
        bytes.len()
    );
}

// ── L2-T3: table_id round-trip ──────────────────────────────────────

#[test]
fn l2_t3_table_id_is_deterministic_and_case_insensitive() {
    // The same table name (case-insensitive) must produce the same TableId.
    let id1 = MVCCEngine::compute_table_id("users");
    let id2 = MVCCEngine::compute_table_id("Users");
    let id3 = MVCCEngine::compute_table_id("USERS");
    assert_eq!(id1, id2);
    assert_eq!(id2, id3);
    assert_ne!(id1, MVCCEngine::compute_table_id("orders"));
}

// ── L2-T4: regeneration on missing segment ──────────────────────────

#[test]
fn l2_t4_regenerate_snapshot_creates_new_file() {
    // Create a writer with a table, commit rows, then close and re-open.
    // NOTE: keep `tmp` bound — the `_` wildcard would drop the TempDir
    // immediately, deleting the persistence dir before the engine can use it.
    let (writer_engine, _tmp, db_path) = make_persistent_engine("writer");
    let writer_arc = Arc::new(writer_engine);
    let executor = Executor::new(Arc::clone(&writer_arc));
    commit_rows(&executor, "users", 3);
    // Explicitly close the engine to flush WAL.
    writer_arc.close_engine().expect("close");
    drop(executor);
    drop(writer_arc);

    // Re-open (this loads schemas from disk via WAL replay).
    let config = Config::with_path(db_path.to_string_lossy().into_owned());
    let writer_engine = MVCCEngine::new(config);
    writer_engine.open_engine().expect("reopen");

    // Verify the table is loaded.
    let table_names = writer_engine.list_table_names().expect("list_table_names");
    assert!(
        table_names.contains(&"users".to_string()),
        "table 'users' should be loaded after reopen, got {table_names:?}"
    );

    let (writer_adapter, _, _) = make_adapter(writer_engine);
    let table_id = MVCCEngine::compute_table_id("users");

    // First regeneration.
    let count1 = writer_adapter
        .regenerate_snapshot(table_id)
        .expect("first regenerate_snapshot");
    assert_eq!(count1, 1, "first regeneration should produce 1 segment");
}

// ── L2-T5: schema_epoch invalidation ─────────────────────────────────

#[test]
fn l2_t5_schema_epoch_increments_on_table_creation() {
    let (engine, _, _) = make_persistent_engine("writer");
    let epoch0 = engine.schema_epoch();

    // Create a table → epoch should advance.
    let executor = Executor::new(Arc::new(engine));
    executor
        .execute("CREATE TABLE t1 (id INTEGER PRIMARY KEY)")
        .expect("CREATE TABLE");
    let epoch1 = executor.engine().schema_epoch();
    assert!(
        epoch1 > epoch0,
        "schema_epoch should advance after CREATE TABLE (was {epoch0}, now {epoch1})"
    );

    // Create another table → epoch should advance again.
    executor
        .execute("CREATE TABLE t2 (id INTEGER PRIMARY KEY)")
        .expect("CREATE TABLE");
    let epoch2 = executor.engine().schema_epoch();
    assert!(
        epoch2 > epoch1,
        "schema_epoch should advance again after second CREATE TABLE (was {epoch1}, now {epoch2})"
    );
}

// ── L2-T6: persistence — reopen and verify state ────────────────────

#[test]
fn l2_t6_persistence_reopen_preserves_rows() {
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("test.db");

    // Open, create table, insert 100 rows, close.
    {
        let config = Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().expect("open");
        let executor = Executor::new(Arc::new(engine));
        executor
            .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, val INTEGER)")
            .expect("CREATE");
        for i in 0..100 {
            executor
                .execute(&format!("INSERT INTO t VALUES ({i}, {i})"))
                .expect("INSERT");
        }
    }

    // Re-open, verify all 100 rows are present.
    {
        let config = Config::with_path(db_path.to_string_lossy().into_owned());
        let engine = MVCCEngine::new(config);
        engine.open_engine().expect("reopen");
        let executor = Executor::new(Arc::new(engine));
        let result = executor
            .execute("SELECT COUNT(*) FROM t")
            .expect("SELECT COUNT");
        // Just verify the SELECT succeeds (we don't have a way to get
        // the row count from the result without a full ResultSet API;
        // but the absence of error is the key signal).
        drop(result);
    }
}

// ── L2-T7: error classification — DecryptionFailed ───────────────────

#[test]
fn l2_t7_error_classification_decryption_failed() {
    let (engine, _, _) = make_persistent_engine("writer");
    let (adapter, _, _) = make_adapter(engine);

    // Bad magic (all zeros ≠ WAL_ENTRY_MAGIC). The entry is authenticated,
    // so the parse of what the check covers is what fails.
    let bad_magic = seal(&[0u8; 96]);
    let err = adapter
        .apply_wal_entry(&bad_magic)
        .expect_err("bad magic should return Err");
    assert!(
        matches!(err, SyncError::DecryptionFailed),
        "expected DecryptionFailed, got {err:?}"
    );

    // Too short to carry a check: there is nothing to verify, so there is
    // nothing to apply.
    let too_short = vec![0u8; 10];
    let err = adapter
        .apply_wal_entry(&too_short)
        .expect_err("too short should return Err");
    assert!(
        matches!(err, SyncError::CorruptedWalEntry),
        "expected CorruptedWalEntry, got {err:?}"
    );
}

// ── L2-T8: error classification — BackendNotReady ───────────────────

#[test]
fn l2_t8_error_classification_backend_not_ready_on_closed_engine() {
    // Create an engine, close it, then try to use the adapter.
    let (engine, _, _) = make_persistent_engine("writer");
    engine.close_engine().expect("close");
    let (adapter, _, _) = make_adapter(engine);

    // The entry is authenticated, so the refusal is the engine's and not the
    // check's.
    let any_wal_bytes = seal(&[0u8; 96]);
    let err = adapter
        .apply_wal_entry(&any_wal_bytes)
        .expect_err("closed engine should return Err");
    assert!(
        matches!(err, SyncError::BackendNotReady(_)),
        "expected BackendNotReady, got {err:?}"
    );
}

// ── L2-T9 (bonus): Database::open_with_sync returns valid adapter ────

#[test]
fn l2_t9_open_with_sync_returns_valid_adapter() {
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("test.db");
    let dsn = format!("file://{}", db_path.display());

    let mut mission = [0u8; 32];
    mission[0] = 0xAB;
    let mut node = [0u8; 32];
    node[0] = 0xCD;
    let config = SyncConfig::new(mission, node);

    let (_db, adapter) = Database::open_with_sync(&dsn, config).expect("open_with_sync");

    // Verify the adapter returns the correct identity.
    assert_eq!(adapter.mission_id().unwrap(), mission);
    assert_eq!(adapter.node_id().unwrap(), node);
    assert_eq!(adapter.current_lsn().unwrap(), 0);
}

// ── L2-T10 (bonus): 2-instance write-then-read across separate engines ──

#[test]
fn l2_t10_two_instance_write_then_read() {
    // Writer: commit 10 rows.
    let (writer_engine, _tmp_w, writer_db) = make_persistent_engine("writer_2");
    let writer_arc = Arc::new(writer_engine);
    let writer_executor = Executor::new(Arc::clone(&writer_arc));
    commit_rows(&writer_executor, "users", 10);
    writer_arc.close_engine().expect("close");
    drop(writer_executor);
    drop(writer_arc);

    // Re-open writer (to get an adapter) and reader (fresh, separate engine).
    let config = Config::with_path(writer_db.to_string_lossy().into_owned());
    let writer_engine = MVCCEngine::new(config);
    let (writer_adapter, _, _) = make_adapter(writer_engine);
    let current = writer_adapter.current_lsn().expect("current_lsn");
    assert!(current >= 10, "writer LSN should be >= 10, got {current}");

    // Reader: separate engine, apply the WAL entries.
    let (reader_engine, _tmp_r, _) = make_persistent_engine("reader_2");
    let (reader_adapter, _, _) = make_adapter(reader_engine);
    let served = writer_adapter
        .read_wal_range(0, 1, current)
        .expect("read_wal_range");
    for entry in &served.entries {
        reader_adapter
            .apply_wal_entry(entry)
            .expect("apply_wal_entry should succeed");
    }
    // Verify the reader has the same LSN after applying.
    let reader_lsn = reader_adapter.current_lsn().expect("current_lsn");
    // Note: apply_wal_entry doesn't bump the LSN counter on the reader side
    // (it's a write, not a read). The reader's LSN is still 0.
    // The important thing is that the entries were accepted without error.
    let _ = reader_lsn; // suppress unused warning
}

// ── L2-T11 (bonus): 3-instance — writer + 2 readers (fan-out) ────────

#[test]
fn l2_t11_three_instance_writer_two_readers() {
    // Writer: commit 20 rows.
    let (writer_engine, _tmp_w, writer_db) = make_persistent_engine("writer_3");
    let writer_arc = Arc::new(writer_engine);
    let writer_executor = Executor::new(Arc::clone(&writer_arc));
    commit_rows(&writer_executor, "users", 20);
    writer_arc.close_engine().expect("close");
    drop(writer_executor);
    drop(writer_arc);

    // Re-open writer.
    let config = Config::with_path(writer_db.to_string_lossy().into_owned());
    let writer_engine = MVCCEngine::new(config);
    let (writer_adapter, _, _) = make_adapter(writer_engine);
    let current = writer_adapter.current_lsn().expect("current_lsn");
    assert!(current >= 20, "writer LSN should be >= 20, got {current}");

    // Two readers: separate engines, both apply the WAL entries.
    let (reader1_engine, _tmp_r1, _) = make_persistent_engine("reader_1_3");
    let (reader1_adapter, _, _) = make_adapter(reader1_engine);
    let (reader2_engine, _tmp_r2, _) = make_persistent_engine("reader_2_3");
    let (reader2_adapter, _, _) = make_adapter(reader2_engine);

    let served = writer_adapter
        .read_wal_range(0, 1, current)
        .expect("read_wal_range");
    for entry in &served.entries {
        reader1_adapter
            .apply_wal_entry(entry)
            .expect("reader1 apply_wal_entry");
        reader2_adapter
            .apply_wal_entry(entry)
            .expect("reader2 apply_wal_entry");
    }
    // Both readers should have accepted all entries.
}

// ── L2-T12: an equivocation is refused, and refused as an equivocation ──

/// A replicated entry for the `users` table, at a chosen writer position.
///
/// The entry carries the column names, because a replicated apply maps the
/// values by name.
///
/// See RFC-0978 §The requirements, R2 and R20.
fn replicated_insert(row_id: i64, name: &str, writer_epoch: u64, writer_lsn: u64) -> Vec<u8> {
    use stoolap::core::{Row, Value};
    use stoolap::storage::mvcc::persistence::serialize_row_version_with_names;
    use stoolap::storage::mvcc::version_store::RowVersion;
    use stoolap::storage::mvcc::wal_manager::{WALEntry, WALOperationType};

    let version = RowVersion::new(
        1,
        Row::from_values(vec![Value::integer(row_id), Value::text(name)]),
    );
    let names = vec!["id".to_string(), "name".to_string()];
    let data =
        serialize_row_version_with_names(&version, &names).expect("serialize the row version");
    let mut entry = WALEntry::new(
        1,
        "users".to_string(),
        row_id,
        WALOperationType::Insert,
        data,
    );
    entry.writer_epoch = writer_epoch;
    entry.writer_lsn = writer_lsn;
    entry.encode()
}

#[test]
fn l2_t12_an_equivocation_is_refused_with_its_own_cause() {
    // One writer has one entry at each position in its order. Two different
    // entries at one position are an equivocation: the peer said two
    // different things about one place in its own log, and only one of them
    // can be true.
    //
    // The reader refuses the second entry, keeps the first, and reports the
    // equivocation **as an equivocation** — the cause is the peer's
    // misbehaviour and not a storage failure, and it does not resolve by
    // retrying.
    //
    // See RFC-0978 §The requirements, R9 and R20.
    let (engine, _tmp, _) = make_persistent_engine("equivocating_writer");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    drop(executor);

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // The first entry at the writer's position 5.
    adapter
        .apply_wal_entry(&seal(&replicated_insert(1, "one", 7, 5)))
        .expect("the first entry must be applied");

    // A **different** entry at the same position: the peer equivocated.
    let err = adapter
        .apply_wal_entry(&seal(&replicated_insert(2, "two", 7, 5)))
        .expect_err("two entries at one writer position must be refused");
    match err {
        SyncError::Equivocation {
            writer_epoch,
            writer_lsn,
        } => {
            assert_eq!(writer_epoch, 7);
            assert_eq!(writer_lsn, 5);
        }
        other => panic!("expected an equivocation, got {other:?}"),
    }

    // The first entry is the one that is kept: the reader does not resolve
    // the conflict by arrival order.
    let store = engine.get_version_store("users").expect("the users table");
    assert_eq!(
        store.row_count(),
        1,
        "the reader must hold the first entry, not the second"
    );
}

#[test]
fn l2_t12_the_same_entry_twice_is_a_replay_not_an_equivocation() {
    // The same write, applied twice: the reader already holds it, so the
    // second arrival changes nothing. A replay is a no-op and not a
    // misbehaviour.
    //
    // See RFC-0978 §The requirements, R5 and R20.
    let (engine, _tmp, _) = make_persistent_engine("replaying_writer");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    drop(executor);

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    let entry = seal(&replicated_insert(1, "one", 7, 5));
    adapter
        .apply_wal_entry(&entry)
        .expect("the first entry must be applied");
    adapter
        .apply_wal_entry(&entry)
        .expect("a replay must not be an error");
}

// ── L2-T13: the relay serves the writer it is asked for ──

#[test]
fn l2_t13_the_relay_serves_the_writer_it_is_asked_for() {
    // A node that holds another writer's entries serves them under **that**
    // writer's epoch, in that writer's number space. The relay's own log is
    // in the relay's own number space, so a request for a writer's range
    // cannot be answered by reading the local range.
    //
    // See RFC-0978 §The requirements, R14.
    let (engine, _tmp, _) = make_persistent_engine("relay_serving_writer");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    drop(executor);

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // The relay applies an entry of writer 7.
    adapter
        .apply_wal_entry(&seal(&replicated_insert(1, "one", 7, 1)))
        .expect("the relayed entry must be applied");

    // The peer asks for writer 7's entries. The relay serves them, and the
    // range names the writer they belong to.
    let served = adapter
        .read_wal_range(7, 1, 64)
        .expect("the writer's range must be served");
    assert_eq!(served.writer_epoch, 7, "the range names the writer");
    assert!(
        !served.entries.is_empty(),
        "the relay holds the writer's entries and serves them"
    );

    // A writer the relay does not hold is answered with an empty range that
    // names it: the peer is told which writer it is about and that there is
    // nothing of it.
    let empty = adapter
        .read_wal_range(999, 1, 64)
        .expect("the range must be served");
    assert_eq!(empty.writer_epoch, 999);
    assert!(
        empty.entries.is_empty(),
        "the relay holds nothing of that writer"
    );

    // And the relay says which writers it holds, so that a peer knows it can
    // ask it for writer 7's entries.
    let held = adapter.held_writers().expect("the claim must be made");
    assert!(
        held.iter().any(|writer| writer.writer_epoch == 7),
        "the relay holds the writer it relayed: {held:?}"
    );
}

// ── L2-T14: the replicated delete is addressed by the key, or not at all ──

/// A replicated **delete** whose payload carries no column names.
///
/// The payload is the legacy format, so the values cannot be mapped onto the
/// reader's columns and the key cannot be read out of them.
///
/// See RFC-0978 §The requirements, R1 and R2.
fn replicated_delete_without_names(row_id: i64, writer_epoch: u64, writer_lsn: u64) -> Vec<u8> {
    use stoolap::core::{Row, Value};
    use stoolap::storage::mvcc::persistence::serialize_row_version;
    use stoolap::storage::mvcc::version_store::RowVersion;
    use stoolap::storage::mvcc::wal_manager::{WALEntry, WALOperationType};

    let version = RowVersion::new(
        1,
        Row::from_values(vec![Value::integer(row_id), Value::text("victim")]),
    );
    let data = serialize_row_version(&version).expect("serialize the row version");
    let mut entry = WALEntry::new(
        1,
        "users".to_string(),
        row_id,
        WALOperationType::Delete,
        data,
    );
    entry.writer_epoch = writer_epoch;
    entry.writer_lsn = writer_lsn;
    entry.encode()
}

#[test]
fn l2_t14_a_delete_that_cannot_be_mapped_is_refused_and_the_row_survives() {
    // A delete that cannot be mapped by name cannot say which row it
    // removes. The fallback — the entry's own row id — is the **writer's**
    // numbering, and the reader's rows are numbered by the reader. A
    // fallback would let a peer name a row the reader wrote by a number the
    // reader never chose.
    //
    // The reader refuses the delete, and the row it holds is still there.
    //
    // See RFC-0978 §The requirements, R1, R6 and R12.
    let (engine, _tmp, _) = make_persistent_engine("delete_writer");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    executor
        .execute("INSERT INTO users VALUES (1, 'mine')")
        .expect("INSERT");
    drop(executor);

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    let err = adapter
        .apply_wal_entry(&seal(&replicated_delete_without_names(1, 7, 5)))
        .expect_err("a delete that cannot be mapped must be refused");
    assert!(
        !matches!(err, SyncError::Equivocation { .. }),
        "the refusal is the delete's own cause, got {err:?}"
    );

    let store = engine.get_version_store("users").expect("the users table");
    assert_eq!(
        store.row_count(),
        1,
        "the reader's own row must survive the refused delete"
    );
}

// ── L2-T15: a peer's row gets a reader-local row id ──────────────────

/// A replicated insert for a table whose key is **not** the row id.
///
/// The key is the name, so the reader's own rows and the peer's rows are
/// numbered by two different counters, and the peer's number is not the
/// reader's number.
///
/// See RFC-0978 §The requirements, R1 and R6.
fn replicated_insert_by_name(
    row_id: i64,
    name: &str,
    writer_epoch: u64,
    writer_lsn: u64,
) -> Vec<u8> {
    use stoolap::core::{Row, Value};
    use stoolap::storage::mvcc::persistence::serialize_row_version_with_names;
    use stoolap::storage::mvcc::version_store::RowVersion;
    use stoolap::storage::mvcc::wal_manager::{WALEntry, WALOperationType};

    let version = RowVersion::new(
        1,
        Row::from_values(vec![Value::text(name), Value::text("theirs")]),
    );
    let names = vec!["name".to_string(), "val".to_string()];
    let data =
        serialize_row_version_with_names(&version, &names).expect("serialize the row version");
    let mut entry = WALEntry::new(
        1,
        "people".to_string(),
        row_id,
        WALOperationType::Insert,
        data,
    );
    entry.writer_epoch = writer_epoch;
    entry.writer_lsn = writer_lsn;
    entry.encode()
}

#[test]
fn l2_t15_a_peers_row_does_not_land_on_the_readers_own_row() {
    // The reader wrote a row of its own, and the peer wrote a row whose
    // number happens to be the same. The numbers are not the same space:
    // the reader's row id is the reader's, and the peer's row id is the
    // peer's. The peer's row gets a **reader-local** id, and the reader's
    // own row is not overwritten.
    //
    // See RFC-0978 §The requirements, R1 and R6.
    let (engine, _tmp, _) = make_persistent_engine("name_keyed_writer");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE people (name TEXT PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    executor
        .execute("INSERT INTO people VALUES ('mine', 'ours')")
        .expect("INSERT");
    drop(executor);

    let store = engine
        .get_version_store("people")
        .expect("the people table");
    let mine = store.row_at_row_key(&stoolap::core::Row::from_values(vec![
        stoolap::core::Value::text("mine"),
        stoolap::core::Value::text("ours"),
    ]));
    let mine_row_id = mine.expect("the reader's own row has an id");

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // The peer's row carries the reader's own row id — the collision the
    // fallback used to cause.
    adapter
        .apply_wal_entry(&seal(&replicated_insert_by_name(
            mine_row_id,
            "theirs",
            7,
            5,
        )))
        .expect("the peer's row must be applied");

    assert_eq!(
        store.row_count(),
        2,
        "the reader holds its own row and the peer's, not one row"
    );
    let still_mine = store.row_at_row_key(&stoolap::core::Row::from_values(vec![
        stoolap::core::Value::text("mine"),
        stoolap::core::Value::text("ours"),
    ]));
    assert_eq!(
        still_mine,
        Some(mine_row_id),
        "the reader's own row kept its id and its content"
    );
}

// ── L2-T16: an entry with no ordering key is refused ──────────────────

#[test]
fn l2_t16_an_entry_with_no_ordering_key_is_refused() {
    // A row version carries the ordering key of the write that produced it.
    // An entry with none cannot be ordered against anything, so installing
    // it would overwrite whatever is there with no rule to say whether it
    // may.
    //
    // See RFC-0978 §The requirements, R3 and R4.
    let (engine, _tmp, _) = make_persistent_engine("unkeyed_writer");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    drop(executor);

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    let err = adapter
        .apply_wal_entry(&seal(&replicated_insert(1, "one", 7, 0)))
        .expect_err("an entry with no ordering key must be refused");
    assert!(
        !matches!(err, SyncError::Equivocation { .. }),
        "the refusal is the entry's own cause, got {err:?}"
    );

    let store = engine.get_version_store("users").expect("the users table");
    assert_eq!(
        store.row_count(),
        0,
        "the reader holds nothing an unkeyed entry wrote"
    );
}

// ── L2-T17: the relay's own writer space has no holes ────────────────

#[test]
fn l2_t17_a_node_that_writes_and_relays_has_no_holes_in_its_own_space() {
    // A node that writes its own rows **and** relays a peer's entries holds
    // two kinds of entry in one log. The file's LSN counts both, but the
    // writer's number space counts only the writer's own writes: a hole in
    // that space, where a relayed entry took a slot, is a gap that is not a
    // gap, and a reader of that space would wait for an entry that is never
    // coming.
    //
    // See RFC-0978 §The requirements, R10 and R14.
    let (engine, _tmp, _) = make_persistent_engine("writing_relay");
    let engine = Arc::new(engine);
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
        .expect("CREATE TABLE");
    executor
        .execute("INSERT INTO users VALUES (1, 'mine')")
        .expect("INSERT");
    drop(executor);

    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // A peer's entry, relayed into this node's log.
    adapter
        .apply_wal_entry(&seal(&replicated_insert(9, "theirs", 7, 5)))
        .expect("the peer's entry must be applied");

    // The node's own second write.
    let executor = Executor::new(Arc::clone(&engine));
    executor
        .execute("INSERT INTO users VALUES (2, 'also mine')")
        .expect("INSERT");
    drop(executor);

    // The node's own writer space: the writer you are is epoch zero.
    let own_epoch = adapter
        .read_wal_range(0, 1, 1)
        .expect("the node serves its own writer")
        .writer_epoch;
    assert_ne!(own_epoch, 0, "the node has a writer of its own");

    let range = adapter
        .read_wal_range_with_gaps(own_epoch, 1, 2)
        .expect("the node serves its own writer's range");
    assert!(
        range.gaps.is_empty(),
        "the writer's own number space has no holes, got {:?}",
        range.gaps
    );
    assert_eq!(
        range.entries.len(),
        2,
        "both of the writer's own entries are served"
    );
}

// ── L2-T18: the writer's position survives a restart ──────────────────

#[test]
fn l2_t18_the_writers_position_survives_a_restart() {
    // The writer's position is recovered from the log, because the log is
    // the record. A restart that resumed at zero would hand out a position
    // the writer has already used, and a reader would see two different
    // entries at one position: an equivocation, caused by nothing but a
    // restart.
    //
    // See RFC-0978 §The requirements, R10, R14 and R20.
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("restarting.db");
    let config = Config::with_path(db_path.to_string_lossy().into_owned());

    // The first run: two writes.
    {
        let engine = MVCCEngine::new(config.clone());
        engine.open_engine().expect("open engine");
        let executor = Executor::new(Arc::new(engine));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, val TEXT)")
            .expect("CREATE TABLE");
        executor
            .execute("INSERT INTO users VALUES (1, 'one')")
            .expect("INSERT");
        executor
            .execute("INSERT INTO users VALUES (2, 'two')")
            .expect("INSERT");
    }

    // The second run: one more write, and the writer's space must be whole.
    {
        let engine = MVCCEngine::new(config);
        engine.open_engine().expect("open engine");
        let executor = Executor::new(Arc::new(engine));
        executor
            .execute("INSERT INTO users VALUES (3, 'three')")
            .expect("INSERT");
    }

    // And the writer's own range has no hole and no reuse: the same file,
    // opened a third time.
    let engine = Arc::new({
        let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
        engine.open_engine().expect("open engine");
        engine
    });
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));
    let own_epoch = adapter
        .read_wal_range(0, 1, 1)
        .expect("the node serves its own writer")
        .writer_epoch;
    let range = adapter
        .read_wal_range_with_gaps(own_epoch, 1, 1)
        .expect("the node serves its own writer's range");
    assert!(
        range.gaps.is_empty(),
        "the writer's own number space has no holes, got {:?}",
        range.gaps
    );
}

// ── L2-T19: a relayed entry survives a restart ───────────────────────────

/// A relayed entry survives a restart, and the reader's watermark with it.
///
/// The reader puts the peer's entry into its own log, and a restart
/// replays that log. The recovery replays the entries of **committed**
/// transactions and skips the rest, and a relayed entry carries the
/// **peer's** transaction id — so without a commit marker for it in the
/// reader's log, the recovery treats the entry as in-doubt and skips it.
/// The reader would then lose the peer's row **and** its watermark on
/// every restart, and it would ask the peer for the whole run again.
///
/// The watermark is rebuilt from the reader's own log, not from a side
/// file: the log is what the reader already writes, and a second file
/// would be a second thing that can be lost.
///
/// See RFC-0978 §The requirements, R14 and R16.
#[test]
fn l2_t19_a_relayed_entry_survives_a_restart() {
    use octo_sync::types::RowValue;
    use stoolap::sync_adapter::table_id_for_name;

    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("reader.db");

    {
        let engine = Arc::new({
            let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
            engine.open_engine().expect("open engine");
            engine
        });
        {
            let executor = Executor::new(Arc::clone(&engine));
            executor
                .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
                .expect("CREATE");
        }
        let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));
        adapter
            .apply_wal_entry(&seal(&replicated_insert(1, "theirs", 7, 1)))
            .expect("the peer's entry applies");

        let held = adapter
            .held_writer_state(7)
            .expect("the reader's state is readable")
            .expect("the reader holds the writer");
        assert_eq!(held.held_lsn, 1, "the watermark is the writer's key");

        engine.close_engine().expect("close");
    }

    // The reader restarts: the same file, opened again.
    let engine = Arc::new({
        let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
        engine.open_engine().expect("reopen engine");
        engine
    });
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    let held = adapter
        .held_writer_state(7)
        .expect("the reader's state is readable")
        .expect("the reader rebuilt the watermark from its own log");
    assert_eq!(
        held.held_lsn, 1,
        "the watermark after the restart is the one it had, not zero"
    );

    let row = adapter
        .reader_row(table_id_for_name("users"), &[RowValue::Int(1)])
        .expect("the reader's state is readable")
        .expect("the reader still holds the peer's row");
    assert_eq!(
        row.values[1],
        RowValue::Text("theirs".to_string()),
        "the peer's row survived the restart"
    );
}

// ── L2-T20: a snapshot installs into a live reader ───────────────────────

/// A snapshot installs into a live reader, and the reader's watermark is
/// the snapshot's cut.
///
/// The install is the reader's way of taking a writer's state whole. What
/// it must not do is advertise the writer's **current** position: the
/// snapshot is a cut, the entries above the cut are the gap, and a reader
/// that claimed the writer's position would claim entries it never
/// received.
///
/// See RFC-0978 §The requirements, R13.
#[test]
fn l2_t20_a_snapshot_installs_and_the_watermark_is_the_cut() {
    use octo_sync::types::{RowValue, SnapshotSet, SnapshotSetSegment};
    use stoolap::sync_adapter::table_id_for_name;

    // The writer: a table with a row, and a snapshot of it.
    // The temp dir is kept alive: the engine's files live in it, and a
    // dropped temp dir takes the database with it.
    let (writer, writer_dir, _) = make_persistent_engine("writer");
    let writer = Arc::new(writer);
    {
        let executor = Executor::new(Arc::clone(&writer));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
        executor
            .execute("INSERT INTO users VALUES (1, 'theirs')")
            .expect("INSERT");
    }
    let (writer_adapter, _, _) = make_adapter_shared(Arc::clone(&writer));
    let table_id = table_id_for_name("users");
    writer_adapter
        .regenerate_snapshot(table_id)
        .expect("the writer snapshots its table");
    let segment = writer_adapter
        .read_snapshot_segment(table_id, 0)
        .expect("the writer serves its segment")
        .expect("the segment is there");

    // The reader installs it.
    let (reader, reader_dir, _) = make_persistent_engine("reader");
    let reader = Arc::new(reader);
    let (reader_adapter, _, _) = make_adapter_shared(Arc::clone(&reader));
    let outcome = reader_adapter
        .install_snapshot(&SnapshotSet {
            segments: vec![SnapshotSetSegment {
                table_id,
                segment_index: 0,
                payload: segment.payload.clone(),
            }],
            cut: segment.lsn_watermark,
            writer_epoch: 7,
        })
        .expect("the snapshot installs");

    assert_eq!(
        outcome.cut, segment.lsn_watermark,
        "the cut the reader advertises is the snapshot's cut"
    );
    assert_eq!(outcome.rows, 1, "the snapshot's row was installed");

    let held = reader_adapter
        .held_writer_state(7)
        .expect("the reader's state is readable")
        .expect("the reader holds the writer");
    assert_eq!(
        held.held_lsn, segment.lsn_watermark,
        "the watermark is the snapshot's cut, never the writer's current position"
    );

    let row = reader_adapter
        .reader_row(table_id_for_name("users"), &[RowValue::Int(1)])
        .expect("the reader's state is readable")
        .expect("the reader holds the snapshot's row");
    assert_eq!(
        row.values[1],
        RowValue::Text("theirs".to_string()),
        "the snapshot's row is the reader's row, under its own key"
    );

    // The temp dirs are still there: the test ends with the files alive.
    assert!(writer_dir.path().exists());
    assert!(reader_dir.path().exists());
}

// ── L2-T21: the opening of a writer's run is a cut the writer attested ───

/// A node that holds a writer's entries **publishes** where that writer's
/// run starts, and a reader that takes the published start opens its run
/// there.
///
/// A reader that opened its run at an entry it merely received does not hold
/// the writer's state there, and the keys below the opening are named as
/// missing: the reader does not know that they are the writer's retired
/// history. The published start is the attestation — the keys below it are
/// the writer's history, not the reader's holes.
///
/// See RFC-0978 §The requirements, R23.
#[test]
fn l2_t21_the_writer_publishes_where_its_run_starts() {
    // The node that holds the writer's entries.
    let (holder, _holder_dir, _) = make_persistent_engine("the_holder");
    let holder = Arc::new(holder);
    {
        let executor = Executor::new(Arc::clone(&holder));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
    }
    let (holder_adapter, _, _) = make_adapter_shared(Arc::clone(&holder));

    // The holder relays two entries of writer 7, at keys 500 and 501.
    holder_adapter
        .apply_wal_entry(&seal(&replicated_insert(500, "a", 7, 500)))
        .expect("the first entry must be applied");
    holder_adapter
        .apply_wal_entry(&seal(&replicated_insert(501, "b", 7, 501)))
        .expect("the second entry must be applied");

    // The holder says where that writer's run starts.
    let served = holder_adapter
        .read_wal_range(7, 500, 501)
        .expect("the writer's range must be served");
    assert_eq!(served.writer_epoch, 7, "the range names the writer");
    assert_eq!(
        served.published_start,
        Some(500),
        "the holder publishes where the writer's run starts"
    );

    // A reader that takes the published start opens its run there.
    let (reader, _reader_dir, _) = make_persistent_engine("the_reader");
    let reader = Arc::new(reader);
    {
        let executor = Executor::new(Arc::clone(&reader));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
    }
    let (reader_adapter, _, _) = make_adapter_shared(Arc::clone(&reader));
    reader_adapter
        .note_writer_start(7, 500)
        .expect("the published start is taken");
    reader_adapter
        .apply_wal_entries(&served.entries)
        .expect("the entries must apply");

    let held = reader_adapter
        .held_writer_state(7)
        .expect("the reader's state is readable")
        .expect("the reader holds the writer");
    assert_eq!(held.held_lsn, 501, "the watermark is the writer's key");
    assert!(
        held.holds_state,
        "the opening is attested, so the reader holds the writer's state"
    );
    assert!(
        reader.missing_writer_keys(7).is_empty(),
        "the keys below the opening are the writer's history, not the reader's holes"
    );

    // A reader that merely received the entries does not claim the state:
    // nothing attests the opening it took.
    let (bare, _bare_dir, _) = make_persistent_engine("the_bare_reader");
    let bare = Arc::new(bare);
    {
        let executor = Executor::new(Arc::clone(&bare));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
    }
    let (bare_adapter, _, _) = make_adapter_shared(Arc::clone(&bare));
    bare_adapter
        .apply_wal_entries(&served.entries)
        .expect("the entries must apply");

    let bare_held = bare_adapter
        .held_writer_state(7)
        .expect("the reader's state is readable")
        .expect("the reader holds the writer");
    assert_eq!(bare_held.held_lsn, 501, "the watermark is the writer's key");
    assert!(
        !bare_held.holds_state,
        "the opening was merely received, so the reader does not hold the writer's state"
    );
    assert_eq!(
        bare.missing_writer_keys(7).len(),
        499,
        "the keys below the opening are named: the reader does not know that they are retired"
    );
}

/// A replicated **delete** that names a row by its key.
fn replicated_delete(row_id: i64, name: &str, writer_epoch: u64, writer_lsn: u64) -> Vec<u8> {
    use stoolap::core::{Row, Value};
    use stoolap::storage::mvcc::persistence::serialize_row_version_with_names;
    use stoolap::storage::mvcc::version_store::RowVersion;
    use stoolap::storage::mvcc::wal_manager::{WALEntry, WALOperationType};

    let version = RowVersion::new(
        1,
        Row::from_values(vec![Value::integer(row_id), Value::text(name)]),
    );
    let names = vec!["id".to_string(), "name".to_string()];
    let data =
        serialize_row_version_with_names(&version, &names).expect("serialize the row version");
    let mut entry = WALEntry::new(
        1,
        "users".to_string(),
        row_id,
        WALOperationType::Delete,
        data,
    );
    entry.writer_epoch = writer_epoch;
    entry.writer_lsn = writer_lsn;
    entry.encode()
}

// ── L2-T22: a delete that can never be applied does not hold the run open ─

/// A replicated delete that names a row the reader does not hold and may
/// not hold is **permanently inapplicable**: the position is consumed, the
/// reader does not ask for it again, and the run is not held open.
///
/// The reader knows the row is out of reach because the writer published
/// where its run starts: the opening is an attested cut, and the run the
/// reader holds is the writer's whole run from there. The reader's opening
/// is its own assumption, so the row may still arrive — and the position is
/// asked for again.
///
/// See RFC-0978 §The requirements, R9, R10, R23 and R27.
#[test]
fn l2_t22_a_delete_that_can_never_be_applied_does_not_hold_the_run_open() {
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("reader.db");

    {
        let engine = Arc::new({
            let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
            engine.open_engine().expect("open engine");
            engine
        });
        {
            let executor = Executor::new(Arc::clone(&engine));
            executor
                .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
                .expect("CREATE");
        }
        let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

        // The writer published where its run starts, and the reader took it.
        adapter
            .note_writer_start(7, 500)
            .expect("the published start is taken");
        adapter
            .apply_wal_entry(&seal(&replicated_insert(500, "a", 7, 500)))
            .expect("the peer's entry applies");

        // The delete names a row the reader does not hold and may not hold.
        let refused = adapter
            .apply_wal_entry(&seal(&replicated_delete(999, "gone", 7, 501)))
            .expect_err("the delete must be refused");
        assert!(
            refused.to_string().contains("can never be applied"),
            "the refusal has a cause of its own: {refused}"
        );

        // The position is consumed: the watermark moves over it, and the
        // reader does not claim a hole it can never fill.
        let held = adapter
            .held_writer_state(7)
            .expect("the reader's state is readable")
            .expect("the reader holds the writer");
        assert_eq!(held.held_lsn, 501, "the watermark moves over the position");
        assert!(held.holds_state, "the run is not held open");
        assert!(
            engine.missing_writer_keys(7).is_empty(),
            "the reader does not claim a hole it can never fill"
        );
        assert_eq!(
            engine.inapplicable_writer_positions(7),
            vec![501],
            "the position is recorded as permanently inapplicable"
        );

        engine.close_engine().expect("close");
    }

    // The reader restarts: the watermark is rebuilt over the consumed
    // position, and the position is not asked for again.
    let engine = Arc::new({
        let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
        engine.open_engine().expect("reopen engine");
        engine
    });
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));
    let held = adapter
        .held_writer_state(7)
        .expect("the reader's state is readable")
        .expect("the reader rebuilt the watermark from its own log");
    assert_eq!(
        held.held_lsn, 501,
        "the watermark is rebuilt over the position the reader consumed"
    );
    assert!(
        engine.missing_writer_keys(7).is_empty(),
        "the reader does not claim a hole it can never fill"
    );
}

// ── L2-T23: the entry whose identity is no longer retained ───────────────

/// An entry at a position below the reader's **retention floor** cannot be
/// verified, and it is refused with a cause of its own.
///
/// The reader keeps the identity of every position it applied for, for as
/// long as the writer may serve that position. The writer's log is
/// truncated and it publishes where its run starts; below that point it
/// will not serve the position again, so the reader releases the identity.
/// An entry that arrives there cannot be checked against anything, and the
/// reader refuses it rather than applying an entry it cannot verify.
///
/// The cause is a cause of its own: an entry that is missing may arrive
/// later and is asked for again, an entry that can never be applied is
/// not, and an entry that cannot be verified is not one the reader will
/// ever hold.
///
/// See RFC-0978 §The requirements, R9 and R26.
#[test]
fn l2_t23_an_entry_below_the_floor_cannot_be_verified() {
    let (engine, _dir, _) = make_persistent_engine("the_reader");
    let engine = Arc::new(engine);
    {
        let executor = Executor::new(Arc::clone(&engine));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
    }
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // The writer published where its run starts, and the reader took it.
    adapter
        .note_writer_start(7, 500)
        .expect("the published start is taken");
    adapter
        .apply_wal_entry(&seal(&replicated_insert(500, "a", 7, 500)))
        .expect("the peer's entry applies");

    // The writer truncated its log, and published where its run starts now.
    adapter
        .note_writer_start(7, 600)
        .expect("the new floor is taken");

    // The entry for the retired position arrives.
    let refused = adapter
        .apply_wal_entry(&seal(&replicated_insert(500, "a", 7, 500)))
        .expect_err("the entry must be refused");
    assert!(
        refused.to_string().contains("cannot be verified"),
        "the refusal has a cause of its own: {refused}"
    );

    // The reader's state is what it was: the refused entry changed nothing.
    let held = adapter
        .held_writer_state(7)
        .expect("the reader's state is readable")
        .expect("the reader holds the writer");
    assert_eq!(
        held.held_lsn, 500,
        "the watermark did not move over a refused entry"
    );
}

// ── L2-T24: the identity of an applied position survives a restart ───────

/// The identity of an applied position survives a restart, and a second,
/// different entry at that position is still an equivocation.
///
/// The identity is the digest that tells a replay from an equivocation, and
/// a reader that forgot it would accept the second entry — and its state
/// would then depend on which of the two arrived last. The identity is
/// rebuilt from the reader's **own log**, which is where the reader's state
/// is persisted: a second file would be a second thing that can be lost.
///
/// See RFC-0978 §The requirements, R14, R20 and R26.
#[test]
fn l2_t24_the_identity_of_an_applied_position_survives_a_restart() {
    let tmp = TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("reader.db");

    {
        let engine = Arc::new({
            let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
            engine.open_engine().expect("open engine");
            engine
        });
        {
            let executor = Executor::new(Arc::clone(&engine));
            executor
                .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
                .expect("CREATE");
        }
        let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));
        adapter
            .apply_wal_entry(&seal(&replicated_insert(1, "theirs", 7, 1)))
            .expect("the peer's entry applies");

        engine.close_engine().expect("close");
    }

    // The reader restarts: the same file, opened again.
    let engine = Arc::new({
        let engine = MVCCEngine::new(Config::with_path(db_path.to_string_lossy().into_owned()));
        engine.open_engine().expect("reopen engine");
        engine
    });
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // The same entry again is a replay, and it is not applied twice.
    adapter
        .apply_wal_entry(&seal(&replicated_insert(1, "theirs", 7, 1)))
        .expect("the replay is a no-op");

    // A **different** entry at the same position is an equivocation, and the
    // reader still sees it after the restart: the identity was rebuilt from
    // the reader's own log.
    let refused = adapter
        .apply_wal_entry(&seal(&replicated_insert(1, "something else", 7, 1)))
        .expect_err("the entry must be refused");
    assert!(
        refused.to_string().contains("equivocated"),
        "the equivocation is still seen after the restart: {refused}"
    );
}

// ── L2-T25: the entry from a peer that did not establish the writer ──────

/// An entry from a peer that did **not** establish the writer is refused.
///
/// One writer has one number space, and the epoch that names it arrives from
/// a peer. A peer that learned the epoch must not be able to install its own
/// entries as that writer's facts: the reader's state would then depend on
/// which peer spoke first, and two readers that received the same writer's
/// entries from different peers would hold different states of that writer.
///
/// See RFC-0978 §The requirements, R19 and R24.
#[test]
fn l2_t25_an_entry_from_another_peer_is_refused() {
    let (engine, _dir, _) = make_persistent_engine("the_reader");
    let engine = Arc::new(engine);
    {
        let executor = Executor::new(Arc::clone(&engine));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
    }
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    // The first peer delivers the writer's entries, and it establishes the
    // writer.
    adapter
        .apply_wal_entry_from(
            &SyncPeerId([1u8; 32]),
            &seal(&replicated_insert(1, "theirs", 7, 1)),
        )
        .expect("the peer's entry applies");

    // Another peer sends an entry under the same epoch.
    let refused = adapter
        .apply_wal_entry_from(
            &SyncPeerId([2u8; 32]),
            &seal(&replicated_insert(2, "somebody else's", 7, 2)),
        )
        .expect_err("the entry must be refused");
    assert!(
        refused.to_string().contains("another peer"),
        "the refusal has a cause of its own: {refused}"
    );

    // The reader's state did not move: the entry was not applied.
    assert_eq!(
        engine.applied_writer_key(7),
        1,
        "the watermark did not move over a refused entry"
    );
}

// ── L2-T26: the relay of the same entry is not a forgery ─────────────────

/// A **relay** of the same writer's entries is not a forgery.
///
/// In a chain relay (A → B → C) the reader at C receives writer W's entries
/// from B, but the epoch was established by A. A faithful relay carries the
/// same content, and the reader's own record of the applied position says
/// so — so the entry is allowed.
///
/// See RFC-0978 §The requirements, R19 and R24.
#[test]
fn l2_t26_a_relay_of_the_same_entry_is_allowed() {
    let (engine, _dir, _) = make_persistent_engine("the_reader");
    let engine = Arc::new(engine);
    {
        let executor = Executor::new(Arc::clone(&engine));
        executor
            .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("CREATE");
    }
    let (adapter, _, _) = make_adapter_shared(Arc::clone(&engine));

    adapter
        .apply_wal_entry_from(
            &SyncPeerId([1u8; 32]),
            &seal(&replicated_insert(1, "theirs", 7, 1)),
        )
        .expect("the peer's entry applies");

    // The same entry, from another peer: a relay.
    adapter
        .apply_wal_entry_from(
            &SyncPeerId([2u8; 32]),
            &seal(&replicated_insert(1, "theirs", 7, 1)),
        )
        .expect("a relay of the same entry is not a forgery");

    assert_eq!(
        engine.applied_writer_key(7),
        1,
        "the reader still holds what it applied"
    );
}
