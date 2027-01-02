pub(crate) mod attempt;
pub(crate) mod provider;
mod resources;
mod session;
mod settings;
mod socket;
pub(crate) mod tests;

use self::provider::{Provider, RelayError};
use self::resources::Resources;
use crate::admin_settings_views::denial::log_model_access_denial;
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::api::vector_management_read::caller::CallerView;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_route_patterns::empty_forbidden;
use crate::pre_call::step_port::PreCall;
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;
use axum::Router;
use axum::extract::{OriginalUri, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, Method, Uri, header, request::Parts};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_core::api::realtime_contracts::close::CloseFrame;
use betterlite_core::api::realtime_websocket_route::{Cleanup, Query, Templates};
use betterlite_core::api::request_body::RequestBodyInput;
use std::collections::BTreeMap;
use std::{mem, sync::Arc};

const PATH: &str = "/v1/realtime";
pub(crate) const PATHS: [&str; 3] = [PATH, "/realtime", "/openai/v1/realtime"];

#[derive(Clone)]
pub(crate) struct Handshake(pub(crate) HeaderMap);

impl Handshake {
    fn protocol(&self) -> Option<HeaderValue> {
        let offers = self.0.get(header::SEC_WEBSOCKET_PROTOCOL)?.to_str().ok()?;
        let first = offers
            .split(',')
            .map(str::trim)
            .find(|offer| !offer.is_empty())?;
        let mut selected = HeaderValue::from_str(first).ok()?;
        selected.set_sensitive(true);
        Some(selected)
    }
}

struct Routes {
    server: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    templates: Templates,
    bodies: RealtimeRequestBodyCache,
    provider: Result<Arc<Provider>, RelayError>,
}

pub(crate) fn mount(
    server: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
) -> Router {
    let provider = Provider::build(&server).map(Arc::new);
    let routes = Routes {
        server,
        pre_call,
        templates: Templates::default(),
        bodies: RealtimeRequestBodyCache::default(),
        provider,
    };
    PATHS
        .into_iter()
        .fold(Router::new(), |router, path| {
            router.route(path, get(upgrade))
        })
        .with_state(Arc::new(routes))
}

fn caller(parts: &Parts) -> Option<UserAPIKeyAuth> {
    if let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() {
        return Some(key.clone());
    }
    let auth = parts.extensions.get::<AuthContext>()?;
    CallerView::from_principal(&auth.principal)
        .ok()
        .map(|view| view.key)
}

async fn upgrade(
    State(routes): State<Arc<Routes>>,
    mut upgrade: WebSocketUpgrade,
    mut parts: Parts,
) -> Response {
    let Some(key) = caller(&parts) else {
        return empty_forbidden();
    };
    let mut resources = Resources::take(&routes.server, key, &parts);
    let query = Query::parse(parts.uri.query().unwrap_or_default());
    let model = match resolve(&routes.server, &resources.key, &query).await {
        Ok(model) => model,
        Err(close) => {
            resources.reject(close).await;
            return empty_forbidden();
        }
    };
    negotiate(&mut parts, &mut upgrade);
    let request = synthetic(parts, &routes.bodies, &model);
    let limit = routes
        .server
        .config
        .sections
        .openai_realtime
        .max_message_size_bytes;
    upgrade
        .max_message_size(limit)
        .max_frame_size(limit)
        .on_upgrade(move |client| async move {
            resources.pending = Some(Cleanup::Cancelled);
            let session = session::Session {
                routes,
                resources,
                request,
                query,
                model,
            };
            Box::pin(session.run(client)).await;
        })
}

async fn resolve(
    server: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    query: &Query,
) -> Result<String, CloseFrame> {
    let model = query.model()?;
    authorize(server, key, model).await?;
    Ok(model.to_owned())
}

fn negotiate(parts: &mut Parts, upgrade: &mut WebSocketUpgrade) {
    if let Some(offered) = parts.extensions.remove::<Handshake>() {
        if let Some(protocol) = offered.protocol() {
            upgrade.set_selected_protocol(protocol);
        }
        parts.headers = offered.0;
    }
}

fn synthetic(mut parts: Parts, bodies: &RealtimeRequestBodyCache, model: &str) -> Parts {
    parts.method = Method::POST;
    let original = mem::replace(&mut parts.uri, Uri::from_static(PATH));
    parts.extensions.insert(OriginalUri(original));
    parts.extensions.insert(RequestBodyInput {
        method: parts.method.to_string(),
        route_path: PATH.to_owned(),
        headers: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body: bodies.body(Some(model)),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    });
    parts
}

fn denied(message: &str) -> CloseFrame {
    CloseFrame {
        code: 1008,
        reason: message.chars().take(120).collect(),
    }
}

async fn authorize(
    server: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    model: &str,
) -> Result<(), CloseFrame> {
    let catalog = server
        .shared
        .router
        .get()
        .map(|router| ConfigCatalog { router });
    let rule = production_rule(server, key, &server.shared.http.tracker, catalog.as_ref())
        .map_err(|error| denied(&error.message))?;
    let context = ModelAccessContext {
        view: rule.view.as_deref(),
        global_model_aliases: &rule.global_model_aliases,
        compaction: None,
        provider: rule
            .provider
            .as_deref()
            .unwrap_or(&UnresolvedProviderInference),
        max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    let admission = rule.member_checks.admission(&context);
    let deps = ResolvedDeps {
        teams: rule.teams.as_deref(),
        projects: rule.projects.as_deref(),
        admission: Some(&admission),
        now: (rule.now)(),
    };
    let requested = RequestedModels::One(model.to_owned());
    if let Err(error) = can_key_call_resolved_model(&requested, key, &context, &deps).await {
        if let Some(denial) = error.denial() {
            log_model_access_denial(denial);
            return Err(denied(&denial.as_proxy_exception().message));
        }
        return Err(denied(&error.to_string()));
    }
    Ok(())
}
