use crate::{
    auth::auth_identity::AuthContext,
    error_body::{denial_response, unauthenticated},
    routes::{team_create::engine::fresh_cipher, with_request_timeout},
    state::{
        ServerState, central_auth_checks::fetches::now, jwt_provisioning::build::build,
        shared::shared_stores,
    },
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Extension, State},
    http::Uri,
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_auth::{
    auth_model_patterns::decision::ModelAccessContext, resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::envelope::DetailBody;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::{
    auto_router_access::{AutoRouterServices, authorize_member_router},
    router_preview_validation::{
        Access, MAX_BYTES, Request, authorize, availability, calls::authorize_member,
        error::PreviewError, parse, validate,
    },
};
use betterlite_server_management::{
    member_router_writes::dependencies::{MemberCatalog, MemberRouterServices},
    model_write_fields::{
        error::Detail,
        teams::{TeamRows, WriterTeamRows},
    },
};
use futures_util::{
    FutureExt as _,
    future::{BoxFuture, Shared},
};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::timeout;

const AVAILABILITY: &str = "/auto_router/availability";

#[derive(Clone)]
struct Preview {
    server: Arc<ServerState>,
    initial_sync: Option<Shared<BoxFuture<'static, ()>>>,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let load_from_db = state.config.sections.model_patch.store_model_in_db;

    // Start the configured sync at setup so preview requests never trigger a reload.
    let initial_sync = (load_from_db
        && shared.db.is_some()
        && shared.router.get().is_some()
        && shared.model_sync.auto_router_catalog.catalog().is_none())
    .then(|| {
        let sync = Arc::clone(&shared.model_sync.deployment_sync);
        let load = shared.client.tracker.spawn(async move {
            sync.add_deployment().await;
        });
        let ready = load.map(|outcome| {
            if let Err(error) = outcome {
                tracing::warn!(%error, "Initial deployment sync stopped");
            }
        });
        ready.boxed().shared()
    });
    let router = Router::new()
        .route(AVAILABILITY, post(handle))
        .route(
            "/auto_router/validate_complexity_router_config",
            post(handle),
        )
        .with_state(Preview {
            server: Arc::clone(state),
            initial_sync,
        });
    with_request_timeout(router)
}

async fn handle(
    State(preview): State<Preview>,
    auth: Option<Extension<AuthContext>>,
    uri: Uri,
    body: Body,
) -> Response {
    let Some(key) = auth.and_then(|Extension(context)| context.principal.source_key.0) else {
        return unauthenticated();
    };
    match run(preview, &key, &uri, body).await {
        Ok(response) => response,
        Err(PreviewError::Body(issue)) => issue.typed(&[]).into_response(),
        Err(error) => {
            let refusal = error.rejection();
            match refusal.detail {
                Detail::Message(detail) => {
                    (refusal.status, Json(DetailBody { detail })).into_response()
                }
                Detail::Error(message) => (
                    refusal.status,
                    Json(DetailBody {
                        detail: BTreeMap::from([("error", message)]),
                    }),
                )
                    .into_response(),
                Detail::Proxy(exception) => denial_response(&exception),
            }
        }
    }
}

#[derive(Deserialize)]
struct Validation {
    team_id: Option<String>,
    complexity_router_config: JsonObject,
}

async fn run(
    preview: Preview,
    key: &UserAPIKeyAuth,
    uri: &Uri,
    body: Body,
) -> Result<Response, PreviewError> {
    let bytes = to_bytes(body, MAX_BYTES)
        .await
        .map_err(|_source| PreviewError::TooLarge)?;
    let caller = TeamCaller::try_from(key).map_err(|_source| PreviewError::NoAccess)?;
    let state = &preview.server;
    let shared = &state.shared;
    let teams = shared_stores(shared).map(|stores| WriterTeamRows { stores });
    let rows = teams.as_ref().map(|source| -> &dyn TeamRows { source });
    if uri.path() == AVAILABILITY {
        let request: Request = parse(&bytes)?;
        let access = authorize(&caller, request.team_id.as_deref(), rows).await?;
        if let Some(ready) = preview.initial_sync {
            // A timeout only drops this waiter. The catalog may already be published.
            let _outcome = timeout(Duration::from_secs(5), ready).await;
        }
        return available(state, &caller, &access, &request).await;
    }
    let input: Validation = parse(&bytes)?;
    let access = authorize(&caller, input.team_id.as_deref(), rows).await?;
    validation(state, key, access, input.complexity_router_config).await
}

async fn available(
    state: &ServerState,
    caller: &TeamCaller,
    access: &Access,
    request: &Request,
) -> Result<Response, PreviewError> {
    let shared = &state.shared;
    let catalog = shared
        .router
        .get()
        .and_then(|_router| shared.model_sync.auto_router_catalog.catalog())
        .ok_or(PreviewError::Unavailable)?;
    let mut baseline = None;
    if let (Some(_), Some(stores)) = (&request.saved_model_id, shared_stores(shared)) {
        match ConfigRepository::new(Some(stores.client()), true)
            .get_param("auto_router_tuning_baseline_v3")
            .await
        {
            Ok(row) => baseline = row,
            Err(source) => tracing::warn!("Heuristic-v1 tuning baseline unavailable: {source}"),
        }
    }
    let view = availability(
        caller,
        access,
        request,
        Some(catalog.as_slice()),
        baseline.as_ref().map(|row| &row.param_value),
    )?;
    Ok(Json(view).into_response())
}

async fn validation(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    access: Access,
    config: JsonObject,
) -> Result<Response, PreviewError> {
    let verdict = validate(config.clone());
    if verdict.valid
        && let Access::Member(team) = access
    {
        check(state, Check::Preview(key, &team, &config)).await?;
    }
    Ok(Json(verdict).into_response())
}

pub(crate) enum Check<'call> {
    Preview(
        &'call UserAPIKeyAuth,
        &'call LiteLLMTeamTable,
        &'call JsonObject,
    ),
    Inference(&'call JsonObject, &'call JsonObject),
}

impl Check<'_> {
    async fn authorize(self, services: &AutoRouterServices<'_>) -> Result<(), PreviewError> {
        match self {
            Check::Preview(key, team, config) => {
                Box::pin(authorize_member(config, None, key, team, services)).await?;
            }
            Check::Inference(marker, kwargs) => {
                Box::pin(authorize_member_router(Some(marker), kwargs, services)).await?;
            }
        }
        Ok(())
    }
}

pub(crate) async fn check(state: &Arc<ServerState>, check: Check<'_>) -> Result<(), PreviewError> {
    let router = state.shared.router.get().ok_or(PreviewError::NoAccess)?;
    let indexes = router.indexes_snapshot();
    let ports = build(state).map_err(|_source| PreviewError::NoAccess)?;
    let shared = &ports.central.collaborators;
    let models = ModelAccessContext {
        view: Some(shared.view.as_ref()),
        global_model_aliases: &shared.global_model_aliases,
        provider: shared.provider.as_ref(),
        compaction: None,
        max_recurse_depth: state.auth_model_patterns.max_recurse_depth,
    };
    let dependencies = MemberRouterServices {
        objects: None,
        admission: &shared.teams.admission(&models),
        catalog: MemberCatalog {
            catalog: &router.catalog_snapshot(),
            model_group_alias: &indexes.aliases,
            routing_groups: &indexes.routing_groups,
            inferred_provider: router.inferred.as_ref(),
        },
        lookup: Some(&ports.teams),
        cipher: &fresh_cipher(&state.config.general_settings.cipher),
    };
    let services = AutoRouterServices {
        teams: &ports.teams,
        memberships: &ports.memberships,
        organizations: &ports.central.org,
        dependencies: &dependencies,
        now: now(),
    };
    check.authorize(&services).await
}
mod tests;
