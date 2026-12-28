use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

pub mod encoding;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
pub mod generation;
pub mod input;
pub mod json;
pub mod metadata;
pub mod payload;
pub mod persist;
pub mod saved_token;
pub mod settings;
pub mod writes;

mod tests;

// The dict-shaped row the source builds: column name to the JSON value it hands the table.
pub type Row = BTreeMap<String, JsonData>;
