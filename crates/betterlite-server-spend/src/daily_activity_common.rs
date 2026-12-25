pub mod dependencies;
pub mod error;
pub mod scope;
pub mod search_records;

mod tests;

// clippy::pub_use is denied workspace-wide, so a pub type alias carries the public names instead of a re-export
pub type DailyActivityDependencies = dependencies::DailyActivityDependencies;
pub type DailyActivityKeySearchResponse = search_records::DailyActivityKeySearchResponse;
pub type DailyActivityScopeError = error::DailyActivityScopeError;
pub type KeyActivityRow = search_records::KeyActivityRow;
pub type StoreActivityDatabase = dependencies::StoreActivityDatabase;
