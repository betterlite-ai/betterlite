#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::ports::{
    OidcHttp, OidcHttpError, OidcRequest, OidcResponse, OidcTokenCache,
};
use secrecy::ExposeSecret as _;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::support::{NoopOidc, block, environment, live};
use crate::coord_redis_boot::env_refs::{
    EnvironmentSecrets, ReferenceRead, ResolveContext, resolve_params,
};
use crate::coord_redis_boot::error::CoordRedisError;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;

#[tokio::test]
async fn oracle_context_resolves_a_host_and_flag_without_a_manager() {
    let env = environment(&[("HOST", "redis.internal"), ("FLAG", "true")]);
    let context = ResolveContext {
        secrets: &EnvironmentSecrets,
        env: &env,
    };
    let config = block(r#"{"host":"os.environ/HOST","ssl":"os.environ/FLAG"}"#);
    let params = resolve_params(&config, &context).await.unwrap();
    assert_eq!(params.host.as_deref(), Some("redis.internal"));
    assert_eq!(params.ssl, Some(true));
}

#[tokio::test]
async fn resolve_params_replaces_a_prefixed_value_from_the_environment() {
    let env = environment(&[("COORD_HOST", "redis.internal")]);
    let secrets = live(env);
    let params = block(r#"{"host": "os.environ/COORD_HOST"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("the reference resolves");
    assert_eq!(params.host.as_deref(), Some("redis.internal"));
}

#[tokio::test]
async fn resolve_params_leaves_a_missing_reference_unset() {
    let env = environment(&[]);
    let secrets = live(env);
    let params = block(r#"{"host": "os.environ/ABSENT"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("an unresolved reference is unset");
    assert!(params.host.is_none());
}

#[tokio::test]
async fn resolve_params_coerces_the_port_reference_to_a_number() {
    let env = environment(&[("COORD_PORT", "6380")]);
    let secrets = live(env);
    let params = block(r#"{"port": "os.environ/COORD_PORT"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("the port reference resolves");
    assert_eq!(params.port, Some(6380));
}

#[tokio::test]
async fn resolve_params_turns_an_empty_port_reference_into_none() {
    let env = environment(&[("COORD_PORT", "")]);
    let secrets = live(env);
    let params = block(r#"{"port": "os.environ/COORD_PORT"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("an empty reference counts as unset");
    assert!(params.port.is_none());
}

#[tokio::test]
async fn resolve_params_coerces_the_ssl_reference_to_a_bool() {
    let env = environment(&[("COORD_SSL", "TRUE"), ("COORD_IAM", "off")]);
    let secrets = live(env);
    let text = r#"{"ssl": "os.environ/COORD_SSL", "aws_iam_serverless": "os.environ/COORD_IAM"}"#;
    let params = block(text)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("the flag references resolve");
    assert_eq!(params.ssl, Some(true));
    assert_eq!(params.aws_iam_serverless, Some(BoolOrText::Bool(false)));
}

#[tokio::test]
async fn resolve_params_rejects_a_boolean_reference_outside_a_typed_field() {
    let env = environment(&[("COORD_USER", "true")]);
    let secrets = live(env);
    let error = block(r#"{"username": "os.environ/COORD_USER"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("a username is text, not a boolean");
    assert!(matches!(error, CoordRedisError::Params(_)));
}

#[tokio::test]
async fn resolve_params_reads_through_the_secret_lookup() {
    let env = environment(&[
        ("COORD_HOST", "coordinator.internal"),
        ("COORD_SSL", "true"),
    ]);
    let secrets = live(env);
    let text = r#"{"host": "os.environ/COORD_HOST", "ssl": "os.environ/COORD_SSL"}"#;
    let params = block(text)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("the environment references resolve");
    assert_eq!(params.host.as_deref(), Some("coordinator.internal"));
    assert_eq!(params.ssl, Some(true));
}

#[tokio::test]
async fn resolve_params_uses_a_looked_up_password_over_the_environment() {
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = environment(&[("COORD_PASSWORD", "from-the-manager")]);
    let env = environment(&[("COORD_PASSWORD", "from-the-env")]);
    let secrets = live_with_reader(reader, None, Arc::new(AsyncMutex::new(env)));
    let params = block(r#"{"password": "os.environ/COORD_PASSWORD"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("the password reference resolves");
    let password = params.password.as_ref().expect("the password is set");
    assert_eq!(password.expose_secret(), "from-the-manager");
}

#[tokio::test]
async fn resolve_params_keeps_the_url_reference_in_a_secret_string() {
    let env = environment(&[("COORD_URL", "redis://:s3cr3t@coordinator.internal:6379")]);
    let secrets = live(env);
    let params = block(r#"{"url": "os.environ/COORD_URL"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("the url reference resolves");
    let url = params.url.as_ref().expect("the url is set");
    assert_eq!(
        url.expose_secret(),
        "redis://:s3cr3t@coordinator.internal:6379"
    );
}

#[tokio::test]
async fn resolve_params_keeps_a_password_literal_in_a_secret_string() {
    let env = environment(&[]);
    let secrets = live(env);
    let params = block(r#"{"password": "literal-secret"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("a literal password needs no lookup");
    let password = params.password.as_ref().expect("the password is set");
    assert_eq!(password.expose_secret(), "literal-secret");
}

#[tokio::test]
async fn resolve_params_rejects_an_invalid_literal_credential() {
    let secrets = live(environment(&[]));
    let error = block(r#"{"sentinel_password":false}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .unwrap_err();
    assert!(matches!(error, CoordRedisError::Params(_)));
    assert!(error.to_string().contains("sentinel_password"));
}

#[tokio::test]
async fn resolve_params_rejects_a_boolean_secret_in_the_password_field() {
    let env = environment(&[("COORD_PASSWORD", "true")]);
    let secrets = live(env);
    let error = block(r#"{"password": "os.environ/COORD_PASSWORD"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("a password must be text");
    assert!(matches!(error, CoordRedisError::Params(_)));
    assert!(error.to_string().contains("password"), "{error}");
}

#[tokio::test]
async fn resolve_params_leaves_values_without_the_prefix_alone() {
    let env = environment(&[("COORD_HOST", "redis.internal")]);
    let secrets = live(env);
    let text = r#"{"host": "redis.internal", "port": 6379, "ssl": true, "password": null, "service_name": "environment/COORD_HOST", "startup_nodes": [{"host": "os.environ/COORD_HOST", "port": 6379}]}"#;
    let params = block(text)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect("nothing needs resolving");
    assert_eq!(params.host.as_deref(), Some("redis.internal"));
    assert_eq!(params.port, Some(6379));
    assert_eq!(params.ssl, Some(true));
    assert!(params.password.is_none());
    assert_eq!(
        params.service_name.as_deref(),
        Some("environment/COORD_HOST")
    );
    let nodes = params.startup_nodes.expect("the nodes parse");
    assert_eq!(nodes[0].host, "os.environ/COORD_HOST");
}

#[tokio::test]
async fn resolve_params_rejects_a_block_that_is_not_a_mapping() {
    let env = environment(&[]);
    let secrets = live(env);
    let error = block(r#""redis://localhost""#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("a non-mapping block fails");
    assert!(matches!(error, CoordRedisError::NotMapping));
    assert_eq!(
        error.to_string(),
        "general_settings.coordination_redis must be a mapping of Redis connection params"
    );
    let array_error = block("[1, 2]")
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("an array block fails");
    assert!(matches!(array_error, CoordRedisError::NotMapping));
}

#[tokio::test]
async fn resolve_params_names_a_reference_with_the_wrong_typed_value() {
    let env = environment(&[("COORD_PORT", "not-a-number")]);
    let secrets = live(env);
    let error = block(r#"{"port": "os.environ/COORD_PORT"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("the port text does not parse");
    assert!(matches!(error, CoordRedisError::Environment(_)));
    assert_eq!(
        error.to_string(),
        "environment variable COORD_PORT must be a number"
    );
}

#[tokio::test]
async fn resolve_params_names_a_flag_reference_that_is_not_a_boolean_word() {
    let env = environment(&[("COORD_SSL", "maybe")]);
    let secrets = live(env);
    let error = block(r#"{"ssl": "os.environ/COORD_SSL"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("the ssl text is not a boolean word");
    assert_eq!(
        error.to_string(),
        "environment variable COORD_SSL must be a bool"
    );
}

#[derive(Default)]
struct PausedOidc {
    started: Notify,
    release: Notify,
}

impl OidcHttp for PausedOidc {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            self.started.notify_one();
            timeout(Duration::from_secs(2), self.release.notified())
                .await
                .map_err(|_elapsed| OidcHttpError::Request {
                    message: "no other task released the lookup".to_owned(),
                })?;
            Ok(OidcResponse {
                status: 200,
                body: b"resolved-token".to_vec(),
            })
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pending_oidc_lookup_lets_another_task_run() {
    let endpoint = Arc::new(PausedOidc::default());
    let lookup = Arc::new(SecretLookup {
        manager: Arc::default(),
        oidc_http: Arc::<PausedOidc>::clone(&endpoint),
        azure_tokens: Arc::new(NoopOidc),
        clock: Arc::new(NoopOidc),
        oidc_cache: OidcTokenCache::default(),
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        endpoint.started.notified().await;
        endpoint.release.notify_one();
    });
    let secrets = LiveSecrets {
        lookup,
        environment: Arc::default(),
    };
    let params = block(r#"{"password": "os.environ/oidc/google/audience"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .unwrap();
    tasks.join_next().await.unwrap().unwrap();
    assert_eq!(params.password.unwrap().expose_secret(), "resolved-token");
}

#[tokio::test]
async fn resolve_params_reports_a_lookup_failure() {
    let env = environment(&[]);
    let secrets = live(env);
    let error = block(r#"{"host": "os.environ/oidc/no-audience"}"#)
        .resolve_params(&secrets, ReferenceRead::Secret)
        .await
        .expect_err("the lookup fails");
    assert!(matches!(error, CoordRedisError::Secrets(_)));
    assert_eq!(
        error.to_string(),
        "OIDC secret name needs a provider and an audience"
    );
}
