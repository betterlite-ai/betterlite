#![cfg(test)]

use super::super::interception::{FILE_SEARCH_ENTRY, refusal_entry};
use crate::api::responses_create::error::{
    InterceptionCause, InterceptionError, ListingFailure, RoundError,
};
use crate::api::responses_file_search_loop::error::FileSearchLoopError as Search;
use crate::api::responses_mcp_discovery::McpToolListing;
use crate::api::responses_mcp_discovery::error::{
    DiscoveryPrepError, ResponsesMcpDiscoveryError as Discovery,
};
use crate::api::responses_mcp_dispatch::error::ResponsesMcpDispatchError as Dispatch;
use crate::api::responses_mcp_dispatch::interception::{DispatchPolicy, SessionFailure, adapt};
use crate::api::responses_mcp_execute::error::ExecuteError;
use betterlite_mcp::allowed_union::UnionError;
use std::convert::identity;
use std::error::Error as _;
use std::iter::successors;

// The scripted core ports use the same failure for all three calls.
impl<T: McpToolListing> DispatchPolicy<T::Error, T::Error> for T {
    const CREATE: fn(Self::Error) -> RoundError = |_| RoundError::Session(SessionFailure::Answer);
    const FOLLOW: fn(Self::Error) -> RoundError = Self::CREATE;
    fn listing(_: Self::Error) -> ListingFailure {
        ListingFailure::Caller
    }
}

#[test]
fn only_file_search_is_refused() {
    let file_search = InterceptionError {
        message: FILE_SEARCH_ENTRY.to_owned(),
        source: None,
    };
    assert_eq!(file_search.message, "responses_emulated_file_search");
    assert!(file_search.source.is_none());
    assert_eq!(refusal_entry(&file_search), Some(FILE_SEARCH_ENTRY));
    assert!(file_search.discovery_denial().is_none());
    let other = InterceptionError {
        message: "responses_mcp_gateway".to_owned(),
        source: None,
    };
    assert_eq!(refusal_entry(&other), None);
}

#[test]
fn discovery_cause_survives_refetch() {
    let listing = Discovery::Listing(ListingFailure::Forbidden("blocked".to_owned()));
    let failure = InterceptionError::discovery(listing, identity);
    assert_eq!(failure.message, "the mcp tool listing failed");
    assert_eq!(failure.discovery_denial(), Some("blocked"));
    let cause = adapt(Dispatch::Refetch(failure), identity, RoundError::Search);
    let repeated = InterceptionError::caused_by(cause);
    assert_eq!(repeated.message, "the second gateway tool listing failed");
    assert_eq!(repeated.discovery_denial(), Some("blocked"));
    assert_eq!(refusal_entry(&repeated), None);
    assert_eq!(
        repeated.source().unwrap().source().unwrap().to_string(),
        "the mcp tool listing failed"
    );
}

#[test]
fn only_gateway_denial_applies() {
    let allowed = Discovery::AllowedServers(ListingFailure::Forbidden("restricted".to_owned()));
    let failure = InterceptionError::discovery(allowed, identity);
    assert_eq!(failure.discovery_denial(), Some("restricted"));
    let invalid = Discovery::Preparation(DiscoveryPrepError::GuardrailsNotList {
        field: "guardrails",
    });
    assert!(
        InterceptionError::discovery(invalid, identity)
            .discovery_denial()
            .is_none()
    );
    let session = Discovery::Listing(ListingFailure::SessionDenied("restricted".to_owned()));
    let denied = InterceptionError::discovery(session, identity);
    assert!(denied.discovery_denial().is_none());
}

#[test]
fn initial_call_keeps_its_source() {
    let initial = Dispatch::InitialCall(RoundError::Logging(ExecuteError::Logging));
    let model = InterceptionError::caused_by(adapt(initial, identity, RoundError::Search));
    assert_eq!(model.message, "the initial Responses call failed");
    assert!(model.discovery_denial().is_none());
    assert!(matches!(
        model.source.as_deref(),
        Some(InterceptionCause::Dispatch(Dispatch::InitialCall(
            RoundError::Logging(ExecuteError::Logging)
        )))
    ));
}

#[test]
fn listing_keeps_access_error() {
    let listing = Discovery::Listing(UnionError::CacheShape);
    let failure = InterceptionError::discovery(listing, ListingFailure::Access);
    assert_eq!(
        failure.source().unwrap().to_string(),
        "the mcp tool listing failed"
    );
    assert!(failure.discovery_denial().is_none());
    assert!(matches!(
        failure.source.as_deref(),
        Some(InterceptionCause::Discovery(Discovery::Listing(
            ListingFailure::Access(UnionError::CacheShape)
        )))
    ));
}

#[test]
fn refetch_keeps_byok_failure() {
    use betterlite_db::mcp::table_access::types::McpTableError;
    use betterlite_db::mcp_user_credentials::types::CredentialError;
    use betterlite_db::postgres_store::errors::DbError;

    let database = McpTableError::Database(DbError::NoDbConnected);
    let listing = Discovery::Listing(CredentialError::Table(database));
    let failure = InterceptionError::discovery(listing, ListingFailure::Byok);
    let cause = adapt(Dispatch::Refetch(failure), identity, RoundError::Search);
    let repeated = InterceptionError::caused_by(cause);
    assert!(repeated.discovery_denial().is_none());
    let stored = successors(repeated.source(), |&error| error.source())
        .find_map(|error| error.downcast_ref::<CredentialError>());
    assert!(matches!(
        stored,
        Some(CredentialError::Table(McpTableError::Database(
            DbError::NoDbConnected
        )))
    ));
}

#[test]
fn follow_up_is_not_refetch() {
    let listing = Discovery::Listing(ListingFailure::Forbidden("blocked".to_owned()));
    let failure = InterceptionError::discovery(listing, identity);
    let search = Dispatch::FileSearch(Search::FollowUp(failure));
    let cause = adapt(search, identity, RoundError::Search);
    let error = InterceptionError::caused_by(cause);
    assert!(error.discovery_denial().is_none());
    assert!(matches!(
        error.source.as_deref(),
        Some(InterceptionCause::Dispatch(Dispatch::FileSearch(
            Search::FollowUp(RoundError::Search(source))
        ))) if source.discovery_denial() == Some("blocked")
    ));
}
