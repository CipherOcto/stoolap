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

//! The identifier rule.
//!
//! One rule, in one place. The lexer accepts an identifier whose first character is
//! alphabetic or `_`, and whose remaining characters are alphanumeric, `_` or `$`.
//! Every name in the system — a table, a column, an index — is a name of that shape.
//!
//! The rule lives here rather than only in the lexer because a name can arrive from
//! outside the SQL surface. A replicated entry carries a table name in its bytes, and
//! that name becomes a key in the schema map and a component of a filesystem path. A
//! name that is not an identifier is not a table name, and a name that is a
//! filesystem path is not a table name either.
//!
//! See RFC-0978 §The requirements, R21.

/// The maximum length of an identifier, in bytes.
///
/// The wire form of a table name is a `u16`, so a name longer than this cannot
/// arrive from a peer anyway; the bound is here so that a name is bounded before
/// it is used, not after.
pub const MAX_IDENTIFIER_LEN: usize = 255;

/// Whether `name` is a valid identifier under the system's naming rule.
///
/// The rule is the lexer's rule: the first character is alphabetic or `_`, and every
/// remaining character is alphanumeric, `_` or `$`. A path separator is none of
/// those, so a name that passes this check cannot escape a directory it is joined
/// into.
pub fn is_valid_identifier(name: &str) -> bool {
    identifier_rejection(name).is_none()
}

/// Why `name` is not a valid identifier, if it is not one.
///
/// Returns `None` when the name is valid, and a short reason otherwise. The reason
/// names the rule that was broken, so that a peer told "the table name is not an
/// identifier" is told *why* it is not one.
pub fn identifier_rejection(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("the name is empty");
    }
    if name.len() > MAX_IDENTIFIER_LEN {
        return Some("the name is longer than the identifier limit");
    }
    let mut chars = name.chars();
    let first = chars.next().expect("name is not empty");
    if !(first.is_alphabetic() || first == '_') {
        return Some("the name does not start with a letter or an underscore");
    }
    for c in chars {
        if !(c.is_alphanumeric() || c == '_' || c == '$') {
            return Some("the name contains a character that is not a letter, a digit, an underscore or a dollar sign");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_shapes_the_lexer_accepts() {
        assert!(is_valid_identifier("users"));
        assert!(is_valid_identifier("_private"));
        assert!(is_valid_identifier("t2"));
        assert!(is_valid_identifier("col$1"));
        assert!(is_valid_identifier("Ünïcode"));
    }

    #[test]
    fn rejects_a_name_that_is_a_path() {
        for name in [
            "../etc",
            "../../somewhere/else",
            "a/b",
            "a\\b",
            "/absolute",
            "./relative",
        ] {
            assert!(
                !is_valid_identifier(name),
                "'{name}' must not be accepted as an identifier"
            );
        }
    }

    #[test]
    fn rejects_the_empty_and_the_oversized() {
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier(&"x".repeat(MAX_IDENTIFIER_LEN + 1)));
        assert!(is_valid_identifier(&"x".repeat(MAX_IDENTIFIER_LEN)));
    }

    #[test]
    fn rejects_a_name_that_starts_with_a_digit_or_a_separator() {
        assert!(!is_valid_identifier("1abc"));
        assert!(!is_valid_identifier(".abc"));
        assert!(!is_valid_identifier("-abc"));
    }

    #[test]
    fn the_rejection_names_the_rule() {
        assert!(identifier_rejection("").is_some());
        assert!(identifier_rejection("users").is_none());
        assert!(identifier_rejection("../etc").is_some());
    }
}
