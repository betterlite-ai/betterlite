#![cfg(test)]
use super::super::{decode::SearchKind, reload::SearchReload, routes::router, state::SearchState};
use crate::{
    db_settings_reload::SettingsReloadError,
    signup_defaults_routes::testing::{Fixture, support::state as signup_state},
};
use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::registry::{
    CallbackRegistry, Registration, identity::CallbackIdentity, phases::CallbackList,
    sink::CallbackSink,
};
use betterlite_server_base::auth_context::{AuthContext, testing::master_caller};
use indexmap::IndexMap;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use tower::ServiceExt as _;

#[derive(Default)]
pub(super) struct ReloadSpy {
    pub calls: Mutex<Vec<SearchKind>>,
    pub fail: bool,
}
#[async_trait]
impl SearchReload for ReloadSpy {
    async fn reload(&self, kind: SearchKind) -> Result<(), SettingsReloadError> {
        self.calls.lock().unwrap().push(kind);
        if self.fail {
            Err(SettingsReloadError::LitellmSettingsNotAnObject)
        } else {
            Ok(())
        }
    }
}

pub(super) fn state(fake: &Arc<Fixture>, reload: &Arc<ReloadSpy>, registered: bool) -> SearchState {
    let source = signup_state(fake, true);
    let mut registry = CallbackRegistry::new(10);
    if registered {
        assert_eq!(
            registry.register(
                CallbackIdentity {
                    class_name: "WebSearchInterceptionLogger".to_owned(),
                    attributes: IndexMap::new()
                },
                CallbackSink::Tracing,
                CallbackList::Callbacks
            ),
            Registration::Registered
        );
    }
    SearchState {
        config: source.config,
        database: source.database,
        runtime: source.runtime,
        audit: source.audit,
        callbacks: Arc::new(RwLock::new(registry)),
        reinitialize: Arc::<ReloadSpy>::clone(reload),
    }
}

pub(super) async fn send(
    fake: &Arc<Fixture>,
    state: SearchState,
    kind: SearchKind,
    body: Option<&str>,
    caller: Option<AuthContext>,
) -> (u16, JsonValue) {
    let prefix = if body.is_some() { "update" } else { "get" };
    let mut request = Request::builder()
        .method(if body.is_some() { "PATCH" } else { "GET" })
        .uri(format!("/{prefix}/{}", kind.endpoint()));
    if let Some(context) = caller {
        request = request.extension(context);
    }
    let response = router(state, Arc::<Fixture>::clone(fake))
        .oneshot(
            request
                .body(Body::from(body.unwrap_or_default().to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

pub(super) async fn get(fake: &Arc<Fixture>, kind: SearchKind) -> (u16, JsonValue) {
    let reloader = Arc::new(ReloadSpy::default());
    send(
        fake,
        state(fake, &reloader, false),
        kind,
        None,
        Some(master_caller()),
    )
    .await
}
