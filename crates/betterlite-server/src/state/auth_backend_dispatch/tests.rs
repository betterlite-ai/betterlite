#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{AgentIdentity as _, AuthError};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;

use super::{StoreAgentIdentity, database_configured};

const URL: &str = "postgresql://user:pass@localhost:5432/betterlite";

fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the test config loads")
}

fn configured(text: &str, environment: &[(&str, &str)]) -> Config {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<String, String>>();
    ConfigLoader { lookup }
        .load(text)
        .expect("the test config loads")
}

// the pending-registration write needs a database from either the config or the environment
#[test]
fn database_configured_reads_both_urls() {
    let absent = config("general_settings:\n  master_key: secret-master-key\n");
    assert!(!database_configured(&absent));
    let empty = config("general_settings:\n  database_url: \"\"\n");
    assert!(!database_configured(&empty));
    let from_config = config(&format!("general_settings:\n  database_url: \"{URL}\"\n"));
    assert!(database_configured(&from_config));
    let from_environment = configured(
        "general_settings:\n  master_key: secret-master-key\n",
        &[("DATABASE_URL", URL)],
    );
    assert!(database_configured(&from_environment));
}

fn verified_claims(text: &str) -> VerifiedClaims {
    let claims: TypedValue = serde_json::from_str(text).unwrap();
    VerifiedClaims::new(claims, JwtAuthSettings::default(), Vec::new())
}

fn managed_agent(binding_revision: Option<&str>) -> ManagedAgentContext {
    ManagedAgentContext {
        agent_id: String::from("agent-1"),
        binding_revision: binding_revision.map(str::to_owned),
        mode: ManagedAgentMode::Autonomous,
        user_id: None,
        subject_oid: None,
    }
}

#[tokio::test]
async fn agent_identity_without_a_database_is_unbound() {
    let identity = StoreAgentIdentity {
        client: None,
        cache: None,
    };
    let resolved = identity
        .resolve(&verified_claims(
            r#"{"iss":"issuer","tid":"tenant","azp":"client"}"#,
        ))
        .await
        .unwrap();
    assert!(resolved.is_none());
}

#[tokio::test]
async fn agent_identity_without_a_database_records_policy_unavailable() {
    let identity = StoreAgentIdentity {
        client: None,
        cache: None,
    };
    let error = identity
        .record(&managed_agent(Some("revision")))
        .await
        .unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a missing store is an identity failure");
    };
    assert_eq!(failure.status, 503);
    assert_eq!(failure.message, "Agent policy could not be loaded");
}

#[tokio::test]
async fn agent_identity_lookup_failure_is_policy_unavailable() {
    let identity = StoreAgentIdentity {
        client: Some(Arc::new(PostgresStore { pool: None })),
        cache: None,
    };
    let error = identity
        .resolve(&verified_claims(
            r#"{"iss":"issuer","tid":"tenant","azp":"client"}"#,
        ))
        .await
        .unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a failed lookup is an identity failure");
    };
    assert_eq!(failure.status, 503);
    assert_eq!(failure.message, "Agent identity could not be loaded");
}

#[tokio::test]
async fn agent_identity_record_denial_is_403() {
    let identity = StoreAgentIdentity {
        client: Some(Arc::new(PostgresStore { pool: None })),
        cache: None,
    };
    let error = identity.record(&managed_agent(None)).await.unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a denied record is an identity failure");
    };
    assert_eq!(failure.status, 403);
    assert_eq!(
        failure.message,
        "Agent authentication requires a binding revision"
    );
}

#[tokio::test]
async fn agent_identity_untyped_claims_are_internal_errors() {
    let identity = StoreAgentIdentity {
        client: None,
        cache: None,
    };
    let error = identity.resolve(&verified_claims("[1]")).await.unwrap_err();
    let AuthError::Failure(failure) = error else {
        panic!("untyped claims are an internal failure");
    };
    assert_eq!(as_proxy_exception(&failure).exception().code, "500");
}
