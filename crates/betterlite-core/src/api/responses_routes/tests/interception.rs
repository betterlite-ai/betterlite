#![cfg(test)]

use super::super::interception::{FILE_SEARCH_ENTRY, refusal_entry};
use crate::api::responses_create::error::InterceptionError;
use crate::api::responses_mcp_discovery::error::{
    DiscoveryPrepError, ResponsesMcpDiscoveryError as Discovery,
};
use crate::api::responses_mcp_dispatch::error::ResponsesMcpDispatchError as Dispatch;
use std::io::{Error, ErrorKind};
#[test]
fn only_file_search_is_refused() {
    let file_search = InterceptionError {
        message: String::from(FILE_SEARCH_ENTRY),
        source: None,
    };
    assert!(file_search.source.is_none());
    assert_eq!(refusal_entry(&file_search), Some(FILE_SEARCH_ENTRY));
    assert!(file_search.discovery_failure::<Error>().is_none());
    let other = InterceptionError {
        message: String::from("something else"),
        source: None,
    };
    assert_eq!(refusal_entry(&other), None);
}

#[test]
fn discovery_cause_survives_refetch() {
    let listing = Discovery::Listing(Error::from(ErrorKind::PermissionDenied));
    let failure = InterceptionError::caused_by(listing);
    assert_eq!(failure.message, "the mcp tool listing failed");
    assert_eq!(
        failure.discovery_failure::<Error>().unwrap().kind(),
        ErrorKind::PermissionDenied
    );
    let dispatch = Dispatch::<Error, Error, _>::Refetch(failure);
    let repeated = InterceptionError::caused_by(dispatch);
    assert_eq!(repeated.message, "the second gateway tool listing failed");
    assert_eq!(
        repeated.discovery_failure::<Error>().unwrap().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(refusal_entry(&repeated), None);
}

#[test]
fn only_discovery_ports_report_listing_failures() {
    let allowed = Discovery::AllowedServers(Error::from(ErrorKind::TimedOut));
    let failure = InterceptionError::caused_by(allowed);
    assert_eq!(
        failure.discovery_failure::<Error>().unwrap().kind(),
        ErrorKind::TimedOut
    );
    let invalid = Discovery::<Error>::Preparation(DiscoveryPrepError::GuardrailsNotList {
        field: "guardrails",
    });
    assert!(
        InterceptionError::caused_by(invalid)
            .discovery_failure::<Error>()
            .is_none()
    );
    let initial = Dispatch::<Error, Error, InterceptionError>::InitialCall(Error::from(
        ErrorKind::PermissionDenied,
    ));
    let model = InterceptionError::caused_by(initial);
    assert_eq!(model.message, "the initial Responses call failed");
    assert!(model.discovery_failure::<Error>().is_none());
}
