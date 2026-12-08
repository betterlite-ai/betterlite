pub mod dataset;
pub mod error;
pub mod outcome;

mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub source: String,
    pub version: String,
    pub commit: String,
}
