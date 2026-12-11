use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::Request,
    response::Response,
};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::registry::{
    CallbackRegistry, identity::CallbackIdentity, phases::CallbackList, sink::CallbackSink,
};
use betterlite_oracle_helper_api::{
    error::{HelperError, OrHelperError as _},
    helper::{Helper, HelperResult},
};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::proxy_config_state::{
    database::ConfigStateDatabase, state::ProxyConfigState,
};
use betterlite_server_ops::{
    config_overlay_port::ConfigOverlayPort,
    db_settings_reload::SettingsReloadError,
    search_settings_routes::{
        decode::SearchKind, reload::SearchReload, routes::router, state::SearchState,
    },
    signup_defaults_routes::testing::{Fixture, Observations},
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, PoisonError},
};
use tokio::{runtime::Builder, sync::RwLock};
use tower::ServiceExt as _;

#[derive(Deserialize)]
pub(crate) struct Input {
    kind: SearchKind,
    body: Option<String>,
    config: BTreeMap<String, JsonValue>,
    connected: bool,
    active: bool,
    admin: Admin,
}
#[derive(Deserialize)]
#[serde(transparent)]
struct Admin(bool);
struct Reload;
#[async_trait]
impl SearchReload for Reload {
    async fn reload(&self, _kind: SearchKind) -> Result<(), SettingsReloadError> {
        Ok(())
    }
}
#[derive(Serialize)]
struct Observation {
    status: u16,
    body: Option<JsonValue>,
    saved: Option<BTreeMap<String, JsonValue>>,
    reloads: usize,
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_config_error()?;
        runtime.block_on(observe(input))
    }
}
async fn observe(input: &Input) -> HelperResult {
    let fake = Arc::new(Fixture {
        config: input.config.clone(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let state = state(input, &fake);
    let request = request(input)?;
    let overlay: Arc<dyn ConfigOverlayPort> = Arc::<Fixture>::clone(&fake);
    let response = router(state, overlay)
        .oneshot(request)
        .await
        .or_config_error()?;
    observation(response, &fake).await
}

async fn observation(response: Response, fake: &Fixture) -> HelperResult {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .or_config_error()?;
    let body = if status < 400 {
        Some(serde_json::from_slice(&bytes).or_config_error()?)
    } else {
        None
    };
    let saved = fake
        .observed
        .saved
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let reloads = fake
        .observed
        .events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|event| *event == "reload")
        .count();
    serde_json::to_value(Observation {
        status,
        body,
        saved,
        reloads,
    })
    .or_config_error()
}
fn state(input: &Input, fake: &Arc<Fixture>) -> SearchState {
    let mut callbacks = CallbackRegistry::new(10);
    if input.active {
        let _registration = callbacks.register(
            CallbackIdentity {
                class_name: "WebSearchInterceptionLogger".to_owned(),
                attributes: IndexMap::new(),
            },
            CallbackSink::Tracing,
            CallbackList::Callbacks,
        );
    }
    let database: Option<Arc<dyn ConfigStateDatabase>> = if input.connected {
        Some(Arc::<Fixture>::clone(fake))
    } else {
        None
    };
    SearchState {
        config: Arc::new(ProxyConfigState::new(PathBuf::from("unused"), true)),
        database,
        runtime: Arc::<Fixture>::clone(fake),
        audit: Arc::<Fixture>::clone(fake),
        callbacks: Arc::new(RwLock::new(callbacks)),
        reinitialize: Arc::new(Reload),
    }
}

fn request(input: &Input) -> Result<Request<Body>, Box<HelperError>> {
    let mut caller = master_caller();
    caller.principal.source_key.0 = None;
    caller.principal.roles = vec![if input.admin.0 {
        Role::PlatformAdmin
    } else {
        Role::PlatformViewer
    }];
    let prefix = if input.body.is_some() {
        "update"
    } else {
        "get"
    };
    Request::builder()
        .method(if input.body.is_some() { "PATCH" } else { "GET" })
        .uri(format!("/{prefix}/{}", input.kind.endpoint()))
        .extension(caller)
        .body(Body::from(input.body.clone().unwrap_or_default()))
        .or_config_error()
}
