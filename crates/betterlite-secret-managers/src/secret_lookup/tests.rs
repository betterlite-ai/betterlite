#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError, TryLockError, Weak};
use std::time::Instant;

use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use tokio::runtime::Builder;

use crate::custom_interface::{
    CustomOperationFailure, CustomParams, CustomSecretError, CustomSecretFuture,
    CustomSecretManager, CustomSecretOperation,
};
use crate::oidc::http_timeouts::OidcHttpTimeouts;
use crate::secret_contracts::SecretFuture;
use crate::secret_lookup::SecretValue;
use crate::secret_lookup::manager::{ManagerState, SharedManager};
use crate::secret_lookup::ports::{OidcHttp, OidcHttpError, OidcRequest, OidcResponse};
use crate::secret_lookup::{ManagerSource, SecretLookup, SecretRequest, SecretResult, TokenScope};
use crate::secret_read_dispatch::SecretManagerClient;
use crate::secret_read_dispatch::settings::SecretManagerSettings;
use crate::secret_types::{KeyManagementSystem, SecretAccessMode};

use self::support::{
    AzureReply, FakeAwsKms, FakeAwsSecrets, FakeAzureTokens, FakeManager, ManagerReply,
    ManualClock, Reply, aws_kms_client_with, aws_secrets_client, aws_secrets_client_with,
    base_lookup, bool_value, capture_logs, custom_client, custom_client_with, environment, jwt,
    manager_state, scripted_lookup, text_value,
};

include!("tests/prefix.rs");
include!("tests/oidc.rs");
include!("tests/manager.rs");
include!("tests/env.rs");
include!("tests/typed.rs");
include!("tests/github_response.rs");
include!("tests/clone.rs");

#[tokio::test]
async fn environment_only_reads_the_environment_and_refuses_oidc() {
    let lookup = SecretLookup::environment_only();
    let manager = lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(manager.is_none());
    let map = environment(&[("NAME", "value")]);
    let prefixed = lookup
        .get_secret(&map, "os.environ/NAME", None)
        .await
        .expect("an environment read should not fail");
    assert_eq!(text_value(prefixed.as_ref()).as_deref(), Some("value"));
    let plain = lookup
        .get_secret(&map, "NAME", None)
        .await
        .expect("an environment read should not fail");
    assert_eq!(text_value(plain.as_ref()).as_deref(), Some("value"));
    let refused = lookup
        .get_secret(&map, "oidc/google/aud", None)
        .await
        .expect_err("an oidc read has no provider to reach");
    assert_eq!(
        refused.to_string(),
        "OIDC request failed: this secret lookup has no OIDC provider"
    );
    assert!(
        lookup
            .azure_tokens
            .token("api://probe")
            .await
            .expect("the azure port answers absent")
            .is_none()
    );
    let before = Instant::now();
    assert!(lookup.clock.now() >= before);
    assert!(lookup.clock.unix_seconds() > 1_000_000_000_i64);
}
