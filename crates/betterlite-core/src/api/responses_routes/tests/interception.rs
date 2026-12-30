#![cfg(test)]

use super::super::interception::{FILE_SEARCH_ENTRY, refusal_entry};
use crate::api::responses_create::error::InterceptionError;
use crate::api::responses_mcp_discovery::error::{
    DiscoveryPrepError, ResponsesMcpDiscoveryError as Discovery,
};
use crate::api::responses_mcp_dispatch::error::ResponsesMcpDispatchError as Dispatch;
use crate::api::responses_mcp_dispatch::interception::DispatchPolicy;
use crate::api::responses_mcp_dispatch::records::DispatchSettings;
use std::error::Error as _;
use std::io::{Error, ErrorKind};

#[test]
fn only_file_search_is_refused() {
    let file_search = InterceptionError {
        message: String::from(FILE_SEARCH_ENTRY),
        source: None,
    };
    assert!(file_search.source.is_none());
    assert_eq!(refusal_entry(&file_search), Some(FILE_SEARCH_ENTRY));
    assert!(file_search.discovery_denial().is_none());
    let other = InterceptionError {
        message: String::from("something else"),
        source: None,
    };
    assert_eq!(refusal_entry(&other), None);
}

#[test]
fn discovery_cause_survives_refetch() {
    let listing = Discovery::Listing(Error::from(ErrorKind::PermissionDenied));
    let failure = InterceptionError::discovery(listing, |error| Some(error.to_string()));
    assert_eq!(failure.message, "the mcp tool listing failed");
    assert_eq!(
        failure.discovery_denial().unwrap(),
        Error::from(ErrorKind::PermissionDenied).to_string()
    );
    let dispatch = Dispatch::<Error, Error, _>::Refetch(failure);
    let repeated = InterceptionError::caused_by(dispatch);
    assert_eq!(repeated.message, "the second gateway tool listing failed");
    assert_eq!(
        repeated.discovery_denial().unwrap(),
        Error::from(ErrorKind::PermissionDenied).to_string()
    );
    assert_eq!(refusal_entry(&repeated), None);
    assert_eq!(
        repeated.source().unwrap().source().unwrap().to_string(),
        "the mcp tool listing failed"
    );
}

#[test]
fn only_discovery_ports_report_listing_failures() {
    let allowed = Discovery::AllowedServers(Error::from(ErrorKind::TimedOut));
    let failure = InterceptionError::discovery(allowed, |error| Some(error.to_string()));
    assert_eq!(
        failure.discovery_denial().unwrap(),
        Error::from(ErrorKind::TimedOut).to_string()
    );
    let invalid = Discovery::<Error>::Preparation(DiscoveryPrepError::GuardrailsNotList {
        field: "guardrails",
    });
    assert!(
        InterceptionError::discovery(invalid, |error| Some(error.to_string()))
            .discovery_denial()
            .is_none()
    );
    let initial = Dispatch::<Error, Error, InterceptionError>::InitialCall(Error::from(
        ErrorKind::PermissionDenied,
    ));
    let model = InterceptionError::caused_by(initial);
    assert_eq!(model.message, "the initial Responses call failed");
    assert!(model.discovery_denial().is_none());
}

#[test]
fn default_policy_keeps_listing_error_unclassified() {
    let listing = Discovery::Listing(Error::from(ErrorKind::PermissionDenied));
    let classify = <DispatchSettings as DispatchPolicy<Error>>::forbidden;
    let failure = InterceptionError::discovery(listing, classify);
    assert_eq!(
        failure.source().unwrap().to_string(),
        "the mcp tool listing failed"
    );
    assert!(failure.discovery_denial().is_none());
}
