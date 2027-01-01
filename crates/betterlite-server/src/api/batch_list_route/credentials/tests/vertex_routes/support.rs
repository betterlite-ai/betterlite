#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::Serving;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::{parts::RouterParts, router::ProxyRouter};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;

pub(super) const FILES: &str = include_str!(
    "../../../../../../../../tools/oracle/cases/api/vertex-services/native-file-lifecycle.yaml"
);

#[derive(Deserialize)]
pub(super) struct Scenario {
    pub(super) config: String,
    pub(super) env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<ModelEntry>,
}

pub(super) fn app(source: &str, address: &str) -> Router {
    let (case, _) = parse_view::<Scenario>(&source.replace("{{upstream}}", address)).unwrap();
    router(boot(&case), Router::new(), Router::new())
}

pub(super) fn boot(case: &Scenario) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: case.env.clone(),
    }
    .load(&case.config)
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, case.env.clone(), None);
    let policy = ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, &case.env).unwrap();
    shared.client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    if !config.model_list.is_empty() {
        let installed = &state.shared;
        let construction = RouterConstruction::from_snapshot(
            installed.environment.clone(),
            config.sections.deployment_construction.ptu_cost_attribution,
        );
        let mut parts = RouterParts::from_config(&config, false, construction);
        let (deployments, _) = parse_view::<Deployments>(&case.config).unwrap();
        parts.entries = deployments.model_list;
        assert!(
            state
                .shared
                .router
                .install(ProxyRouter::build(parts).unwrap())
        );
    }
    state
}

pub(super) async fn call(gateway: Router, request: Request<Body>, status: StatusCode) -> String {
    let response = gateway.oneshot(request).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(parts.status, status, "{body}");
    body
}

pub(super) async fn upstream(server: Serving) -> Captured {
    finish_upstream(server).await.unwrap()
}

pub(super) async fn finish_upstream(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

pub(super) const NAMED_ACCOUNT_CONFIG: &str = "
general_settings: {master_key: sk-test}
credential_list:
  - credential_name: account
    credential_info: {}
    credential_values:
      vertex_credentials: {project_id: team}
      vertex_ai_credentials: {project_id: alias}
      extra_headers: null
      custom_endpoint: LEGACY_FLAG
      gcs_bucket_name: shared
      allow_legacy_cloud_file_ids: LEGACY_FLAG
model_list:
  - model_name: south
    litellm_params: {model: vertex_ai/gemini-2.5-flash, litellm_credential_name: account, vertex_credentials: inline.json, gcs_bucket_name: beta}
    model_info: {id: south-id}
";

pub(super) const NAMED_UPLOAD_KEY: &str = "api_key: named-key, vertex_credentials: absent.json";
pub(super) const CLEARED_UPLOAD_FIELDS: &str =
    "api_key: null, gcs_bucket_name: null, bucket_name: selected-docs";

pub(super) fn named_upload(fields: &str) -> String {
    let account = format!(
        "  credential_list:
    - credential_name: account
      credential_info: {{}}
      credential_values: {{api_base: \"{upstream}\", {fields}}}
  model_list:",
        upstream = "{{upstream}}",
    );
    FILES
        .replace(
            r#"api_base: "{{upstream}}""#,
            "api_base: http://127.0.0.1:1\n        litellm_credential_name: account\n        api_key: inline-key",
        )
        .replace("  model_list:", &account)
}

pub(super) const UPLOAD_HEADERS: &str =
    "extra_headers: {Authorization: 'Bearer configured-header'}";
