use std::error::Error;

use betterlite_policy::registry::RegistryError;
use betterlite_policy::row_adapter::PolicyClause;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
pub enum VersionOperation {
    #[strum(to_string = "getting versions")]
    GetVersions,
    #[strum(to_string = "creating new version")]
    CreateVersion,
    #[strum(to_string = "updating version status")]
    UpdateStatus,
    #[strum(to_string = "comparing versions")]
    CompareVersions,
    #[strum(to_string = "deleting all versions")]
    DeleteVersions,
}

impl VersionOperation {
    // The table takes a clause, so each update payload round-trips through the JSON tree serde writes
    pub(super) fn clause<Failure, Changes>(
        self,
        changes: &Changes,
    ) -> Result<PolicyClause, PolicyVersionError<Failure>>
    where
        Failure: Error + Send + Sync + 'static,
        Changes: Serialize,
    {
        let text = serde_json::to_string(changes)
            .map_err(|failure| PolicyVersionError::Json(self, failure).logged())?;
        serde_json::from_str(&text)
            .map_err(|failure| PolicyVersionError::Json(self, failure).logged())
    }
}

// B3242's two table handles carry their own failure types, and the lifecycle reads one and writes the other
#[derive(Debug, thiserror::Error)]
pub enum TableFailure<Policy, Source>
where
    Policy: Error + Send + Sync + 'static,
    Source: Error + Send + Sync + 'static,
{
    #[error(transparent)]
    Policy(Policy),
    #[error(transparent)]
    Source(Source),
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyVersionError<Failure>
where
    Failure: Error + Send + Sync + 'static,
{
    #[error("Error {}: {}", .0, .1)]
    Database(VersionOperation, #[source] Failure),
    #[error("Error {}: {}", .0, .1)]
    Json(VersionOperation, #[source] serde_json::Error),
    #[error("Error {}: Source policy {} not found", .0, .1)]
    SourceNotFound(VersionOperation, String),
    #[error(
        "Error {}: Source policy name '{}' does not match '{}'",
        .0,
        .1,
        .2
    )]
    SourceNameMismatch(VersionOperation, String, String),
    #[error("Error {}: No production version found for policy '{}'", .0, .1)]
    NoProduction(VersionOperation, String),
    #[error("Error {}: Policy with ID {} not found", .0, .1)]
    PolicyNotFound(VersionOperation, String),
    #[error("Error {}: Policy {} not found", .0, .1)]
    VersionNotFound(VersionOperation, String),
    #[error("Error {}: Invalid status '{}'. Use 'published' or 'production'.", .0, .1)]
    InvalidStatus(VersionOperation, String),
    #[error(
        "Error {}: Only draft versions can be published. Current status: '{}'.",
        .0,
        .1
    )]
    OnlyDraftCanBePublished(VersionOperation, String),
    #[error(
        "Error {}: Only draft or published versions can be promoted to production. Current: '{}'.",
        .0,
        .1
    )]
    OnlyDraftOrPublished(VersionOperation, String),
    #[error(
        "Error {}: Cannot promote draft directly to production. Publish the version first.",
        .0
    )]
    DraftCannotBePromoted(VersionOperation),
    #[error("Error {}: {}", .0, .1)]
    RegistryParse(VersionOperation, #[source] RegistryError),
}

impl<Failure> PolicyVersionError<Failure>
where
    Failure: Error + Send + Sync + 'static,
{
    #[must_use]
    pub fn logged(self) -> Self {
        tracing::error!("{self}");
        self
    }
}
