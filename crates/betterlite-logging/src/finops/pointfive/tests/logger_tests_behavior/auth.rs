use std::sync::Arc;
use std::time::Instant;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_secret_managers::oidc::http_timeouts::OidcHttpTimeouts;
use betterlite_secret_managers::secret_lookup::ports::OidcRequest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::finops::pointfive::logger::client::UploadClientSource as _;
use crate::finops::pointfive::logger::error::PointFiveError;

use super::support::{FakeHttp, MutableEnvironment, default_params, service};

fn environment(pairs: &[(&str, &str)]) -> Arc<dyn EnvironmentLookup + Send + Sync> {
    Arc::new(MutableEnvironment::with(pairs))
}

async fn resolved_key(
    params: &PointFiveInitParams,
    environment: Arc<dyn EnvironmentLookup + Send + Sync>,
) -> Result<String, PointFiveError> {
    let http = FakeHttp::default();
    service(&http, environment)
        .upload_client(params)
        .await
        .map(|client| client.api_key.expose_secret().to_owned())
}

fn params_with_key(key: &str) -> PointFiveInitParams {
    let mut params = default_params();
    params.api_key = Some(SecretString::from(key));
    params
}

#[tokio::test]
async fn the_configured_key_wins_over_the_environment() {
    let key = resolved_key(
        &params_with_key("configured-key"),
        environment(&[("POINTFIVE_API_KEY", "environment-key")]),
    )
    .await
    .expect("the key resolves");
    assert_eq!(key, "configured-key");
}

#[tokio::test]
async fn the_environment_key_is_used_when_the_params_have_none() {
    let key = resolved_key(
        &PointFiveInitParams::default(),
        environment(&[("POINTFIVE_API_KEY", "environment-key")]),
    )
    .await
    .expect("the key resolves");
    assert_eq!(key, "environment-key");
}

#[tokio::test]
async fn a_literal_key_is_used_as_is() {
    let key = resolved_key(&params_with_key("literal-key"), environment(&[]))
        .await
        .expect("the key resolves");
    assert_eq!(key, "literal-key");
}

#[tokio::test]
async fn an_environment_reference_is_resolved_from_the_environment() {
    let key = resolved_key(
        &params_with_key("os.environ/POINTFIVE_CONFIGURED_KEY"),
        environment(&[("POINTFIVE_CONFIGURED_KEY", "resolved-key")]),
    )
    .await
    .expect("the key resolves");
    assert_eq!(key, "resolved-key");
}

#[tokio::test]
async fn an_unresolved_environment_reference_is_a_missing_key() {
    let error = resolved_key(
        &params_with_key("os.environ/POINTFIVE_CONFIGURED_KEY"),
        environment(&[]),
    )
    .await
    .expect_err("the reference resolves to nothing");
    assert!(matches!(error, PointFiveError::MissingApiKey));
}

#[tokio::test]
async fn an_empty_configured_key_falls_back_to_the_environment() {
    let key = resolved_key(
        &params_with_key(""),
        environment(&[("POINTFIVE_API_KEY", "environment-key")]),
    )
    .await
    .expect("the key resolves");
    assert_eq!(key, "environment-key");
}

#[tokio::test]
async fn an_empty_environment_key_counts_as_unset() {
    let error = resolved_key(
        &PointFiveInitParams::default(),
        environment(&[("POINTFIVE_API_KEY", "")]),
    )
    .await
    .expect_err("the key is missing");
    assert!(matches!(error, PointFiveError::MissingApiKey));
}

#[tokio::test]
async fn a_missing_key_reports_the_value_error_message() {
    let error = resolved_key(&PointFiveInitParams::default(), environment(&[]))
        .await
        .expect_err("the key is missing");
    assert_eq!(
        error.to_string(),
        "pointfive logging requires an api key. Set POINTFIVE_API_KEY, or litellm_settings.pointfive_params.api_key in config.yaml"
    );
}

#[tokio::test]
async fn an_environment_key_that_disappears_is_missing_again() {
    let environment = MutableEnvironment::with(&[("POINTFIVE_API_KEY", "environment-key")]);
    let http = FakeHttp::default();
    let service = service(&http, Arc::new(environment.clone()));
    let client = service
        .upload_client(&PointFiveInitParams::default())
        .await
        .expect("the default params resolve to a client");
    assert_eq!(client.api_key.expose_secret(), "environment-key");
    environment.unset("POINTFIVE_API_KEY");
    assert!(matches!(
        service.upload_client(&PointFiveInitParams::default()).await,
        Err(PointFiveError::MissingApiKey)
    ));
}

#[tokio::test]
async fn the_upload_client_takes_its_retries_from_the_params() {
    let mut params = params_with_key("configured-key");
    params.max_upload_retries = 5;
    let http = FakeHttp::default();
    let client = service(&http, environment(&[]))
        .upload_client(&params)
        .await
        .expect("the client builds");
    assert_eq!(client.max_retries, 5);
}

#[tokio::test]
async fn the_secret_reader_carries_no_oidc_provider() {
    let http = FakeHttp::default();
    let service = service(&http, environment(&[]));
    assert!(
        service
            .secrets
            .azure_tokens
            .token("api://pointfive")
            .await
            .expect("the azure provider reads nothing")
            .is_none()
    );
    let error = service
        .secrets
        .oidc_http
        .get(OidcRequest {
            url: "https://oidc.example/token".to_owned(),
            query: Vec::new(),
            headers: Vec::new(),
            timeouts: OidcHttpTimeouts::DEFAULT,
        })
        .await
        .err()
        .expect("there is no oidc transport");
    assert!(
        error
            .to_string()
            .contains("this secret lookup has no OIDC provider")
    );
    assert!(service.secrets.clock.now() <= Instant::now());
    assert!(service.secrets.clock.unix_seconds() > 1_600_000_000);
}
