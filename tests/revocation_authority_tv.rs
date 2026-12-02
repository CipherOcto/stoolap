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

//! The revocation authority's byte-exact fixture, on the substrate's side.
//!
//! The cipherocto tree holds the same fixture and the same bytes. This test is
//! the check that the two trees read the same encoding: the committed fixture
//! here must be the bytes the shared crate publishes, and the substrate must
//! accept a row that carries them and refuse one that carries a tampered copy.
//!
//! A change to the encoding breaks **both** trees at once, and the fixture has
//! to be regenerated on both sides deliberately. That is the point of pinning
//! it — two encodings would look exactly like a forgery.
//!
//! See RFC-0978 §The requirements, R18.

use std::path::PathBuf;

use stoolap::core::schema::{Schema, SchemaBuilder};
use stoolap::core::types::DataType;
use stoolap::core::{Error, Row, Value};
use stoolap::storage::mvcc::row_authority::{verify_row_authority, AUTHORITY_COLUMN};

/// The committed fixture: the hex of one signed revocation record.
const FIXTURE_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/revocation_tv_0957a2.hex"
);

fn committed_fixture() -> Vec<u8> {
    let path = PathBuf::from(FIXTURE_PATH);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the fixture must be readable at {}: {e}", path.display()));
    let hex: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(!hex.is_empty(), "the fixture must not be empty");
    hex::decode(&hex).unwrap_or_else(|e| panic!("the fixture must be hex: {e}"))
}

/// A table whose authority column cannot be empty.
fn revocations_schema() -> Schema {
    SchemaBuilder::new("revocations")
        .column("cap_root_hash", DataType::Blob, false, true)
        .column(AUTHORITY_COLUMN, DataType::Blob, false, false)
        .build()
}

#[test]
fn the_shared_crate_publishes_the_committed_bytes() {
    assert_eq!(
        committed_fixture(),
        octo_protocol::revocation::REVOCATION_TV_FIXTURE,
        "the shared crate's fixture and the committed fixture must be the same bytes"
    );
}

#[test]
fn a_row_carrying_the_fixture_is_accepted() {
    let schema = revocations_schema();
    let row = Row::from_values(vec![
        Value::blob(vec![7u8; 32]),
        Value::blob(committed_fixture()),
    ]);
    verify_row_authority(&schema, &row, "revocations")
        .expect("the fixture is a signed record, so the row must be accepted");
}

#[test]
fn a_row_carrying_a_tampered_authority_is_refused() {
    let schema = revocations_schema();
    let mut bytes = committed_fixture();
    // The capability being revoked is the first field's value. Its bytes
    // start after the field id and the length prefix, so the tamper lands on
    // the hash itself and not on the encoding around it: changing it changes
    // the signed bytes, so the signature no longer covers them.
    bytes[8] ^= 0xff;
    let row = Row::from_values(vec![Value::blob(vec![7u8; 32]), Value::blob(bytes)]);
    let err = verify_row_authority(&schema, &row, "revocations")
        .expect_err("a tampered authority must be refused, not accepted");
    match err {
        Error::WalEntryAuthorityInvalid { table, reason } => {
            assert_eq!(table, "revocations");
            assert!(!reason.is_empty(), "the refusal must name the cause");
        }
        other => panic!("expected an authority refusal, got {other:?}"),
    }
}

#[test]
fn a_row_that_drops_its_authority_is_refused() {
    // The table says every row has an authority. A row that arrives without
    // one is claiming something the table does not allow, and a peer that can
    // make that claim can make it about an authority.
    let schema = revocations_schema();
    let row = Row::from_values(vec![Value::blob(vec![7u8; 32])]);
    let err = verify_row_authority(&schema, &row, "revocations")
        .expect_err("a row that drops its authority must be refused");
    match err {
        Error::WalEntryAuthorityInvalid { table, reason } => {
            assert_eq!(table, "revocations");
            assert!(
                reason.contains("does not allow"),
                "the refusal must say the column cannot be empty, got: {reason}"
            );
        }
        other => panic!("expected an authority refusal, got {other:?}"),
    }
}
