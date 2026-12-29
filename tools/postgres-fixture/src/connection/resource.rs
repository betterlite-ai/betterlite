use super::{ConnectionOptions, quote_identifier};

mod tests;

#[derive(Debug)]
pub struct Ownership {
    pub(super) resource: Resource,
    pub(super) admin: Box<ConnectionOptions>,
}

#[derive(Debug)]
pub(super) struct Resource(pub(super) String);

impl Resource {
    pub(super) fn create_statement(&self, template: &str) -> String {
        // Parallel WAL_LOG copies wait on each other's WAL writes even with fsync disabled in CI.
        format!(
            "CREATE DATABASE {} TEMPLATE {} STRATEGY FILE_COPY",
            quote_identifier(&self.0),
            quote_identifier(template)
        )
    }

    pub(super) fn drop_statement(&self) -> String {
        format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(&self.0)
        )
    }
}
