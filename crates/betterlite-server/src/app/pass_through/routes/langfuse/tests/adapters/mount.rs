use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_passthrough::langfuse_passthrough::route::langfuse_router;
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::super::super::dependencies;
use super::super::{FixedResolver, PRIVATE_ADDRESS, loaded};
use super::sdk_request;
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::routes::tests::state_in;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

struct Auth(&'static str);

#[async_trait]
impl VertexKeyAuth for Auth {
    async fn authenticate(
        &self,
        _api_key: &SecretString,
        _request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let fields = serde_json::from_str(self.0).unwrap();
        Ok(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap())
    }
}

struct Forward {
    target: &'static str,
    host: Option<&'static str>,
}

#[async_trait]
impl PassThroughRoutes for Forward {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        assert_eq!(params.target, self.target);
        let host = params
            .custom_headers
            .get("host")
            .map(|value| value.to_str().unwrap());
        assert_eq!(host, self.host);
        let expected = if self.target == PROXY_TARGET {
            "Basic cGstZW52OnNrLWVudg=="
        } else {
            "Basic cGs6c2s="
        };
        assert_eq!(params.custom_headers["authorization"], expected);
        Ok(call.response)
    }
}

const TEAM: &str = r#"{"team_id":"blue"}"#;
const SETTINGS: &str = "
litellm_settings:
  default_team_settings:
    - team_id: blue
      callback_vars:
        langfuse_public_key: pk
        langfuse_secret_key: sk
        langfuse_host: https://langfuse.internal
";
const HOST_TARGET: &str = "https://langfuse.internal/api/public/projects";
const PROXY_TARGET: &str = "https://proxy.example/api/public/projects";

fn state(extra: &str, target: &'static str, host: Option<&'static str>) -> PassThroughState {
    let config = loaded(&format!("{SETTINGS}{extra}"));
    let environment = BTreeMap::from([
        (
            "LANGFUSE_HOST".to_owned(),
            "https://proxy.example".to_owned(),
        ),
        ("LANGFUSE_PUBLIC_KEY".to_owned(), "pk-env".to_owned()),
        ("LANGFUSE_SECRET_KEY".to_owned(), "sk-env".to_owned()),
    ]);
    let mut ps = PassThroughState::new(&state_in(&config, environment)).unwrap();
    ps.ports.relay = Arc::new(RelayAdapter {
        routes: Arc::new(Forward { target, host }),
    });
    ps
}

#[rstest]
#[case::private_default("", TEAM, StatusCode::BAD_REQUEST, HOST_TARGET, None)]
#[case::disabled(
    "  user_url_validation: false",
    TEAM,
    StatusCode::OK,
    HOST_TARGET,
    None
)]
#[case::verified(
    "  user_url_allowed_hosts: [langfuse.internal]",
    TEAM,
    StatusCode::OK,
    HOST_TARGET,
    Some("langfuse.internal")
)]
#[case::unverified(
    "  user_url_allowed_hosts: [langfuse.internal]\n  ssl_verify: false",
    TEAM,
    StatusCode::OK,
    "https://10.0.0.5/api/public/projects",
    Some("langfuse.internal")
)]
#[case::env("", "{}", StatusCode::OK, PROXY_TARGET, None)]
#[case::invalid_legacy(
    "",
    r#"{"team_metadata":{"callback_settings":{"callback_vars":{"unknown":"invalid"}}}}"#,
    StatusCode::BAD_REQUEST,
    PROXY_TARGET,
    None
)]
#[case::invalid_team_map(
    "    - team_id: red\n      callback_vars: []",
    r#"{"team_id":"red"}"#,
    StatusCode::BAD_REQUEST,
    PROXY_TARGET,
    None
)]
#[case::invalid_team_host(
    "    - team_id: red\n      callback_vars: {langfuse_host: 42}",
    r#"{"team_id":"red"}"#,
    StatusCode::BAD_REQUEST,
    PROXY_TARGET,
    None
)]
#[case::null_host(
    "    - team_id: red\n      callback_vars: {langfuse_host: null}",
    r#"{"team_id":"red"}"#,
    StatusCode::OK,
    PROXY_TARGET,
    None
)]
#[tokio::test]
async fn mounted_policy_controls_dynamic_hosts(
    #[case] extra: &str,
    #[case] principal: &'static str,
    #[case] status: StatusCode,
    #[case] target: &'static str,
    #[case] host: Option<&'static str>,
) {
    let ps = state(extra, target, host);
    let auth = Arc::new(Auth(principal));
    let resolver = FixedResolver {
        address: PRIVATE_ADDRESS,
    };
    let app = langfuse_router(dependencies(&ps, auth, resolver));
    let reply = app.oneshot(sdk_request()).await.unwrap();
    assert_eq!(reply.status(), status);
}

#[rstest]
#[case::typed(
    "turn_off_message_logging: true\n        langfuse_prompt_version: 42",
    StatusCode::OK
)]
#[case::sampling(
    "langsmith_sampling_rate: 0.3\n        arize_error_sampling_rate: 1\n        arize_success_sampling_rate: 0",
    StatusCode::OK
)]
#[case::disabled("litellm_disabled_callbacks: [s3, gcs]", StatusCode::OK)]
#[case::unknown("unexpected: 5", StatusCode::BAD_REQUEST)]
#[case::bad_version("langfuse_prompt_version: 0.5", StatusCode::BAD_REQUEST)]
#[case::bad_list("litellm_disabled_callbacks: [3]", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn typed_team_variables_keep_credentials(#[case] fields: &str, #[case] status: StatusCode) {
    let extra = format!("        {fields}\n  user_url_validation: false");
    let ps = state(&extra, HOST_TARGET, None);
    let auth = Arc::new(Auth(TEAM));
    let resolver = FixedResolver {
        address: PRIVATE_ADDRESS,
    };
    let app = langfuse_router(dependencies(&ps, auth, resolver));
    assert_eq!(app.oneshot(sdk_request()).await.unwrap().status(), status);
}

#[tokio::test]
async fn unknown_number_cannot_select_proxy_credentials() {
    let extra = "    - team_id: red\n      callback_vars: {unknown_number: 1}";
    let ps = state(extra, PROXY_TARGET, None);
    let auth = Arc::new(Auth(r#"{"team_id":"red"}"#));
    let resolver = FixedResolver {
        address: PRIVATE_ADDRESS,
    };
    let app = langfuse_router(dependencies(&ps, auth, resolver));
    assert_eq!(
        app.oneshot(sdk_request()).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
}
