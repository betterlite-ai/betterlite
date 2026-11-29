mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use betterlite_config::sections::component_contracts::WorkerRegistryEntry;
use betterlite_config::sections::ui_discovery::Settings;
use serde::Serialize;

const UI_CONFIG_PATH: &str = "/.well-known/litellm-ui-config";
// the same document under the prefix a proxy mounted at /litellm is reached by
const MOUNTED_UI_CONFIG_PATH: &str = "/litellm/.well-known/litellm-ui-config";

// A bool on the wire; the newtype keeps clippy's struct_excessive_bools off the discovery document
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct WireFlag(pub bool);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerEntry {
    pub worker_id: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiDiscoveryResponse {
    pub server_root_path: String,
    pub proxy_base_url: Option<String>,
    pub auto_redirect_to_sso: WireFlag,
    pub admin_ui_disabled: WireFlag,
    pub sso_configured: WireFlag,
    pub hide_default_credentials_hint: WireFlag,
    pub is_control_plane: WireFlag,
    pub mcp_stdio_enabled: WireFlag,
    pub workers: Vec<WorkerEntry>,
}

#[derive(Debug, Clone)]
pub struct UiDiscoveryInputs {
    pub settings: Settings,
    pub server_root_path: String,
    pub proxy_base_url: Option<String>,
    pub sso_configured: bool,
    pub hide_default_credentials_hint: bool,
    pub workers: Vec<WorkerRegistryEntry>,
}

#[derive(Debug, Clone)]
pub struct UiDiscovery {
    inputs: UiDiscoveryInputs,
    auto_redirect_to_sso: bool,
}

impl UiDiscovery {
    #[must_use]
    pub const fn new(inputs: UiDiscoveryInputs) -> Self {
        let auto_redirect_to_sso =
            inputs.sso_configured && inputs.settings.auto_redirect_ui_login_to_sso.0;
        Self {
            inputs,
            auto_redirect_to_sso,
        }
    }

    #[must_use]
    pub fn response(&self) -> UiDiscoveryResponse {
        let workers: Vec<WorkerEntry> = self
            .inputs
            .workers
            .iter()
            .map(|entry| WorkerEntry {
                worker_id: entry.worker_id.clone(),
                name: entry.name.clone(),
                url: entry.url.clone(),
            })
            .collect();
        UiDiscoveryResponse {
            server_root_path: self.inputs.server_root_path.clone(),
            proxy_base_url: self.inputs.proxy_base_url.clone(),
            auto_redirect_to_sso: WireFlag(self.auto_redirect_to_sso),
            admin_ui_disabled: WireFlag(self.inputs.settings.admin_ui_disabled.0),
            sso_configured: WireFlag(self.inputs.sso_configured),
            hide_default_credentials_hint: WireFlag(self.inputs.hide_default_credentials_hint),
            is_control_plane: WireFlag(!workers.is_empty()),
            mcp_stdio_enabled: WireFlag(self.inputs.settings.mcp_stdio_enabled.0),
            workers,
        }
    }
}

pub fn routes(discovery: Arc<UiDiscovery>) -> Router {
    let get_ui_config =
        |State(state): State<Arc<UiDiscovery>>| async move { Json(state.response()) };
    Router::new()
        .route(UI_CONFIG_PATH, get(get_ui_config))
        .route(MOUNTED_UI_CONFIG_PATH, get(get_ui_config))
        .with_state(discovery)
}
