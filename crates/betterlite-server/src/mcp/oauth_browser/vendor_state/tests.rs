#![cfg(test)]

use betterlite_mcp::gateway_dcr::ports::{LookupVendorCredential as _, VendorCredentialState};
use rstest::rstest;

use super::VendorState;
use crate::mcp::oauth_browser::ports::ReadFailure;
use crate::mcp::oauth_browser::tests::support::{FakeCredentials, credential, fixed_now};

fn state(read: &FakeCredentials) -> VendorState<'_, FakeCredentials> {
    VendorState {
        read,
        now: fixed_now(),
        buffer_seconds: 0,
    }
}

#[tokio::test]
async fn no_stored_credential_is_absent() {
    let read = FakeCredentials::default();
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Absent
    );
}

#[rstest]
#[case(ReadFailure::NoDatabase)]
#[case(ReadFailure::Failed)]
#[tokio::test]
async fn a_failed_read_is_unavailable(#[case] failure: ReadFailure) {
    let read = FakeCredentials {
        credential: None,
        failure: Some(failure),
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Unavailable
    );
}

#[tokio::test]
async fn a_live_access_token_is_present() {
    let read = FakeCredentials {
        credential: Some(credential(
            Some("token"),
            None,
            Some("2030-01-01T00:00:00Z"),
        )),
        failure: None,
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Present
    );
}

#[tokio::test]
async fn an_expired_token_with_a_refresh_token_is_present() {
    let read = FakeCredentials {
        credential: Some(credential(
            Some("token"),
            Some("refresh"),
            Some("2020-01-01T00:00:00Z"),
        )),
        failure: None,
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Present
    );
}

#[tokio::test]
async fn an_expired_token_without_a_refresh_token_is_absent() {
    let read = FakeCredentials {
        credential: Some(credential(
            Some("token"),
            None,
            Some("2020-01-01T00:00:00Z"),
        )),
        failure: None,
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Absent
    );
}

#[tokio::test]
async fn a_credential_without_an_access_token_is_absent() {
    let read = FakeCredentials {
        credential: Some(credential(
            None,
            Some("refresh"),
            Some("2030-01-01T00:00:00Z"),
        )),
        failure: None,
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Absent
    );
}

#[tokio::test]
async fn an_unparsable_expiry_never_counts_as_expired() {
    let read = FakeCredentials {
        credential: Some(credential(Some("token"), None, Some("not-a-time"))),
        failure: None,
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Present
    );
}

#[tokio::test]
async fn the_refresh_buffer_makes_a_soon_expiring_token_absent() {
    let read = FakeCredentials {
        credential: Some(credential(
            Some("token"),
            None,
            Some("2024-01-01T00:00:05Z"),
        )),
        failure: None,
    };
    assert_eq!(
        state(&read).lookup("user-1", "server-1").await,
        VendorCredentialState::Present
    );
    let buffered = VendorState {
        read: &read,
        now: fixed_now(),
        buffer_seconds: 10,
    };
    assert_eq!(
        buffered.lookup("user-1", "server-1").await,
        VendorCredentialState::Absent
    );
}
