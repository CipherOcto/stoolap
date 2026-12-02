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

//! The check a relayed row's authority must pass.
//!
//! A relayed row may carry an **authority**: a signed record that says who
//! made the change and over what. The reader checks it before it installs
//! the row, and refuses the row when the check fails.
//!
//! # Why the encoding is not here
//!
//! The canonical encoding of the signed bytes lives in the cipherocto tree
//! (`octo-protocol`), and this substrate depends on it the way it depends on
//! everything else it shares with that tree: by git. The reason is not
//! tidiness. A peer that computed the signed bytes differently would compute
//! a different content address for the same record, and refuse it — and that
//! failure looks exactly like a forgery.
//!
//! So this module does the substrate's half and nothing more: find the
//! authority in the row, hand the bytes over, and report what came back.
//! What a revocation *means* is not the substrate's business.
//!
//! See RFC-0978 §The requirements, R18.

use crate::core::schema::Schema;
use crate::core::{Error, Row, Value};

/// The column a relayed row carries its authority in.
///
/// The name comes from the shared tree, so the two sides agree on where the
/// authority is without either of them having to know the other's schema.
pub const AUTHORITY_COLUMN: &str = octo_protocol::revocation::AUTHORITY_COLUMN;

/// Check the authority a row carries.
///
/// A row without the authority column carries no authority, and no check is
/// made. A row with the column and no value in it carries none either — unless
/// the column is declared **not nullable**, in which case the table says every
/// row has an authority and a row that arrives without one is refused. That
/// asymmetry is deliberate: it is what stops a peer from dropping the
/// authority out of a row to get past the check.
///
/// A row with a value in it carries an authority, and the authority must
/// verify: the signature over the signed bytes, and the content address
/// matching those bytes.
///
/// The check is made by the shared tree, so the substrate needs neither the
/// record's type nor the encoding nor a borsh dependency.
pub fn verify_row_authority(schema: &Schema, row: &Row, table: &str) -> Result<(), Error> {
    let Some((index, column)) = schema.find_column(AUTHORITY_COLUMN) else {
        // The row carries no authority column, so it carries no authority.
        return Ok(());
    };

    // A column the table declares not nullable must arrive with a value. The
    // row is not merely missing one: it is claiming something the table does
    // not allow, and a peer that can make that claim can make it about an
    // authority.
    let required = !column.nullable;

    let Some(value) = row.get(index) else {
        if required {
            return Err(Error::WalEntryAuthorityInvalid {
                table: table.to_string(),
                reason: format!(
                    "the row carries no value in the {AUTHORITY_COLUMN} column, and the \
                     table does not allow that column to be empty"
                ),
            });
        }
        // A row with fewer values than columns has no value in the
        // authority column, and so carries no authority.
        return Ok(());
    };

    let bytes = match value {
        Value::Blob(bytes) => bytes.as_ref(),
        Value::Null(_) => {
            if required {
                return Err(Error::WalEntryAuthorityInvalid {
                    table: table.to_string(),
                    reason: format!(
                        "the row's {AUTHORITY_COLUMN} column is empty, and the table does \
                         not allow that column to be empty"
                    ),
                });
            }
            return Ok(());
        }
        other => {
            return Err(Error::WalEntryAuthorityInvalid {
                table: table.to_string(),
                reason: format!(
                    "the {AUTHORITY_COLUMN} column holds a {:?}, not the bytes of a signed record",
                    other.data_type()
                ),
            });
        }
    };

    octo_protocol::revocation::verify_authority_bytes(bytes).map_err(|e| {
        Error::WalEntryAuthorityInvalid {
            table: table.to_string(),
            reason: e.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::schema::SchemaBuilder;
    use crate::core::types::DataType;
    use crate::core::Row;

    fn users_schema() -> Schema {
        SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .build()
    }

    #[test]
    fn a_row_without_the_authority_column_carries_no_authority() {
        let schema = users_schema();
        let row = Row::from_values(vec![Value::integer(1), Value::text("a")]);
        verify_row_authority(&schema, &row, "users").expect("no authority, no check");
    }

    #[test]
    fn a_row_with_an_empty_authority_carries_no_authority() {
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column("name", DataType::Text, true, false)
            .column(AUTHORITY_COLUMN, DataType::Blob, true, false)
            .build();
        let row = Row::from_values(vec![
            Value::integer(1),
            Value::text("a"),
            Value::Null(DataType::Blob),
        ]);
        verify_row_authority(&schema, &row, "users").expect("a null authority is no authority");
    }

    #[test]
    fn a_row_with_an_unreadable_authority_is_refused() {
        let schema = SchemaBuilder::new("users")
            .column("id", DataType::Integer, false, true)
            .column(AUTHORITY_COLUMN, DataType::Blob, true, false)
            .build();
        let row = Row::from_values(vec![
            Value::integer(1),
            Value::blob(b"not a record".to_vec()),
        ]);
        let err = verify_row_authority(&schema, &row, "users")
            .expect_err("an unreadable authority must be refused");
        match err {
            Error::WalEntryAuthorityInvalid { table, reason } => {
                assert_eq!(table, "users");
                // The reason is the shared crate's, so the assertion is on
                // what the shared crate says and not on a phrase this tree
                // owns. The parse is strict: a blob that is not a record
                // fails on its first field.
                assert!(
                    reason.contains("revocation record"),
                    "the refusal must name the record it could not read, got: {reason}"
                );
            }
            other => panic!("expected an authority refusal, got {other:?}"),
        }
    }
}
