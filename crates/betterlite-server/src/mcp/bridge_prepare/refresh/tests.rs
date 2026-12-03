#![cfg(test)]
use super::RefreshPreparation as _;
use crate::mcp::active_subjects::SubjectReadError;
use crate::mcp::bridge_prepare::{BridgeMintSettings, BridgePrep};
use crate::mcp::credential_write::tests::{Jwt, Store, jwt, subjects};
use betterlite_mcp::bridge_credentials::envelope_keys_from_master_key;
use betterlite_mcp::bridge_mint::error::BridgeMintError;
use betterlite_mcp::envelope::models::SubjectType;
use betterlite_mcp::envelope::{
    EnvelopeIdentity, RefreshCredential, SealedEnvelope, mint_refresh_envelope,
};
use betterlite_secrets::secret_codec::OsNonces;
use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::foreign(Some("upstream-refresh"))]
#[tokio::test]
async fn refuses_unsealed_refresh(#[case] candidate: Option<&str>) {
    let mut prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            master_key: None,
            jwt_client_field_set: false,
        },
    };
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    assert_eq!(
        prep.prepare_bridge_refresh("server", candidate, now)
            .await
            .unwrap_err(),
        BridgeMintError::NotConfigured
    );
    prep.settings.master_key = Some(SecretString::from("master"));
    assert_eq!(
        prep.prepare_bridge_refresh("server", candidate, now)
            .await
            .unwrap_err(),
        BridgeMintError::InvalidRefresh
    );
}
#[rstest]
#[case::refused(SubjectReadError::Refused, BridgeMintError::InvalidRefresh)]
#[case::unavailable(SubjectReadError::Unavailable, BridgeMintError::IdentityUnavailable)]
#[case::fault(SubjectReadError::Faulted, BridgeMintError::IdentityFaulted)]
#[case::other(SubjectReadError::Other, BridgeMintError::IdentityUnresolvable)]
#[tokio::test]
async fn unwraps_refresh_and_revalidates(
    #[case] failure: SubjectReadError,
    #[case] expected: BridgeMintError,
) {
    let RefreshFixture {
        mut prep,
        envelope,
        now,
        identity,
    } = refresh_fixture();
    let opened = prep
        .prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), now)
        .await
        .unwrap();
    assert_eq!(opened.ready.identity, identity);
    assert_eq!(opened.upstream_refresh_token.expose_secret(), "upstream");
    assert_eq!(opened.upstream_scope.as_deref(), Some("read"));
    assert_eq!(
        prep.prepare_bridge_refresh("foreign", Some(envelope.token.expose_secret()), now)
            .await
            .unwrap_err(),
        BridgeMintError::InvalidRefresh
    );
    let later = DateTime::from_timestamp(1_780_000_001, 0).unwrap();
    assert_eq!(
        prep.prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), later)
            .await
            .unwrap_err(),
        BridgeMintError::InvalidRefresh
    );
    prep.subjects.store.key = Err(failure);
    assert_eq!(
        prep.prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), now)
            .await
            .unwrap_err(),
        expected
    );
}

struct RefreshFixture {
    prep: BridgePrep<Store, Jwt>,
    envelope: SealedEnvelope,
    now: DateTime<Utc>,
    identity: EnvelopeIdentity,
}
fn refresh_fixture() -> RefreshFixture {
    let master = SecretString::from("master");
    let keys = envelope_keys_from_master_key(&master).unwrap();
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    let identity = EnvelopeIdentity {
        server_id: "server".to_owned(),
        subject_type: SubjectType::KeyHash,
        subject: "hash".to_owned(),
    };
    let credential = RefreshCredential {
        refresh_token: SecretString::from("upstream"),
        scope: Some("read".to_owned()),
        expires_in: Some(1),
    };
    let envelope =
        mint_refresh_envelope(identity.clone(), credential, &keys, now, &OsNonces).unwrap();
    let prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            master_key: Some(master),
            jwt_client_field_set: false,
        },
    };
    RefreshFixture {
        prep,
        envelope,
        now,
        identity,
    }
}
