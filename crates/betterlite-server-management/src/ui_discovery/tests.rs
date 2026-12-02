#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::component_contracts::WorkerRegistryEntry;
use betterlite_config::sections::ui_discovery::{Settings, UiDiscoveryFlag};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    MOUNTED_UI_CONFIG_PATH, UI_CONFIG_PATH, UiDiscovery, UiDiscoveryInputs, WireFlag, WorkerEntry,
    routes,
};

const DEFAULT_DOCUMENT: &str = r#"{"server_root_path":"","proxy_base_url":null,"auto_redirect_to_sso":false,"admin_ui_disabled":false,"sso_configured":false,"hide_default_credentials_hint":false,"is_control_plane":false,"mcp_stdio_enabled":false,"workers":[]}"#;

const FULL_DOCUMENT: &str = r#"{"server_root_path":"/gateway","proxy_base_url":"https://proxy.example.com","auto_redirect_to_sso":true,"admin_ui_disabled":true,"sso_configured":true,"hide_default_credentials_hint":true,"is_control_plane":true,"mcp_stdio_enabled":true,"workers":[{"worker_id":"worker-1","name":"west","url":"https://west.example.com"}]}"#;

fn base_inputs() -> UiDiscoveryInputs {
    UiDiscoveryInputs {
        settings: Settings::default(),
        server_root_path: String::new(),
        proxy_base_url: None,
        sso_configured: false,
        hide_default_credentials_hint: false,
        workers: Vec::new(),
    }
}

fn settings(flags: [bool; 3]) -> Settings {
    let [auto_redirect, admin_ui_disabled, mcp_stdio_enabled] = flags;
    Settings {
        auto_redirect_ui_login_to_sso: UiDiscoveryFlag(auto_redirect),
        admin_ui_disabled: UiDiscoveryFlag(admin_ui_disabled),
        mcp_stdio_enabled: UiDiscoveryFlag(mcp_stdio_enabled),
    }
}

fn loaded_settings(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load(source)
        .unwrap()
        .sections
        .ui_discovery
}

fn worker(worker_id: &str, name: &str, url: &str) -> WorkerRegistryEntry {
    WorkerRegistryEntry {
        worker_id: worker_id.to_owned(),
        name: name.to_owned(),
        url: url.to_owned(),
    }
}

#[test]
fn defaults_are_empty_and_false() {
    let response = UiDiscovery::new(base_inputs()).response();
    assert_eq!(response.server_root_path, "");
    assert_eq!(response.proxy_base_url, None);
    assert_eq!(response.auto_redirect_to_sso, WireFlag(false));
    assert_eq!(response.admin_ui_disabled, WireFlag(false));
    assert_eq!(response.sso_configured, WireFlag(false));
    assert_eq!(response.hide_default_credentials_hint, WireFlag(false));
    assert_eq!(response.is_control_plane, WireFlag(false));
    assert_eq!(response.mcp_stdio_enabled, WireFlag(false));
    assert!(response.workers.is_empty());
}

#[test]
fn an_empty_proxy_base_url_stays_an_empty_string() {
    let mut inputs = base_inputs();
    inputs.proxy_base_url = Some(String::new());
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(response.proxy_base_url.as_deref(), Some(""));
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"server_root_path":"","proxy_base_url":"","auto_redirect_to_sso":false,"admin_ui_disabled":false,"sso_configured":false,"hide_default_credentials_hint":false,"is_control_plane":false,"mcp_stdio_enabled":false,"workers":[]}"#
    );
}

#[test]
fn auto_redirect_needs_sso_configured() {
    let mut inputs = base_inputs();
    inputs.settings = loaded_settings("{}", &[("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "true")]);
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(response.auto_redirect_to_sso, WireFlag(false));
    assert_eq!(response.sso_configured, WireFlag(false));
}

#[test]
fn auto_redirect_reads_the_environment() {
    let mut inputs = base_inputs();
    inputs.settings = loaded_settings("{}", &[("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "true")]);
    inputs.sso_configured = true;
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(response.auto_redirect_to_sso, WireFlag(true));
}

#[test]
fn auto_redirect_reads_general_settings() {
    let mut inputs = base_inputs();
    inputs.settings = loaded_settings(
        "general_settings: {auto_redirect_ui_login_to_sso: true}",
        &[],
    );
    inputs.sso_configured = true;
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(response.auto_redirect_to_sso, WireFlag(true));
}

#[rstest]
#[case::admin_ui_only([false, true, false])]
#[case::mcp_stdio_only([false, false, true])]
fn admin_ui_disabled_and_mcp_stdio_are_copied(#[case] flags: [bool; 3]) {
    let [auto_redirect, admin_ui_disabled, mcp_stdio_enabled] = flags;
    let mut inputs = base_inputs();
    inputs.settings = settings(flags);
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(response.admin_ui_disabled, WireFlag(admin_ui_disabled));
    assert_eq!(response.mcp_stdio_enabled, WireFlag(mcp_stdio_enabled));
    assert_eq!(response.auto_redirect_to_sso, WireFlag(auto_redirect));
}

#[test]
fn a_worker_registry_makes_the_proxy_a_control_plane() {
    let mut inputs = base_inputs();
    inputs.workers = vec![
        worker("worker-1", "west", "https://west.example.com"),
        worker("worker-2", "east", "http://east.example.com"),
    ];
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(response.is_control_plane, WireFlag(true));
    assert_eq!(
        response.workers,
        [
            WorkerEntry {
                worker_id: "worker-1".to_owned(),
                name: "west".to_owned(),
                url: "https://west.example.com".to_owned(),
            },
            WorkerEntry {
                worker_id: "worker-2".to_owned(),
                name: "east".to_owned(),
                url: "http://east.example.com".to_owned(),
            },
        ]
    );
}

#[test]
fn an_empty_registry_is_not_a_control_plane() {
    let response = UiDiscovery::new(base_inputs()).response();
    assert_eq!(response.is_control_plane, WireFlag(false));
    assert!(response.workers.is_empty());
}

#[test]
fn the_document_uses_litellms_field_order() {
    let mut inputs = base_inputs();
    inputs.settings = settings([true, true, true]);
    inputs.server_root_path = "/gateway".to_owned();
    inputs.proxy_base_url = Some("https://proxy.example.com".to_owned());
    inputs.sso_configured = true;
    inputs.hide_default_credentials_hint = true;
    inputs.workers = vec![worker("worker-1", "west", "https://west.example.com")];
    let response = UiDiscovery::new(inputs).response();
    assert_eq!(serde_json::to_string(&response).unwrap(), FULL_DOCUMENT);
}

#[test]
fn the_paths_name_the_litellm_routes() {
    assert_eq!(UI_CONFIG_PATH, "/.well-known/litellm-ui-config");
    assert_eq!(
        MOUNTED_UI_CONFIG_PATH,
        "/litellm/.well-known/litellm-ui-config"
    );
}

#[tokio::test]
async fn both_paths_answer_the_same_document_without_an_authorization_header() {
    let direct = get("/.well-known/litellm-ui-config", None).await;
    let mounted = get("/litellm/.well-known/litellm-ui-config", None).await;
    assert_eq!(direct.status, StatusCode::OK);
    assert_eq!(mounted.status, StatusCode::OK);
    assert_eq!(direct.content_type.as_deref(), Some("application/json"));
    assert_eq!(direct.body, DEFAULT_DOCUMENT.as_bytes());
    assert_eq!(mounted.body, direct.body);
}

#[tokio::test]
async fn a_bearer_header_does_not_change_the_document() {
    let anonymous = get("/.well-known/litellm-ui-config", None).await;
    let bearer = get(
        "/.well-known/litellm-ui-config",
        Some("Bearer sk-not-a-real-key"),
    )
    .await;
    assert_eq!(bearer.status, StatusCode::OK);
    assert_eq!(bearer.body, anonymous.body);
}

struct Reply {
    status: StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
}

async fn get(path: &str, authorization: Option<&str>) -> Reply {
    let discovery = Arc::new(UiDiscovery::new(base_inputs()));
    let mut request = Request::builder().method("GET").uri(path);
    if let Some(value) = authorization {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = routes(discovery)
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        content_type,
        body: body.to_vec(),
    }
}
