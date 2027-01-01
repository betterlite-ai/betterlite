use super::{Duration, HandleErrorLayer, ServiceBuilder};
use crate::routing::fallback_management::{Invalid, configuration::settings_store, parse};
use crate::state::ServerState;
use crate::state::shared::routed_stores;
use axum::extract::{Path, Query, State, rejection::QueryRejection};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router, body::Bytes};
use betterlite_server_ops::fallback_management::{Kind, Repository, Service};
use serde::Deserialize;
use std::sync::Arc;
type Answer = Result<Response, Invalid>;
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let cfg = &state.config;
    let store = if cfg.sections.model_patch.store_model_in_db {
        routed_stores(state).map(|stores| -> Arc<dyn Repository> { Arc::new(stores) })
    } else {
        None
    };
    let names = cfg.model_list.iter().map(|item| item.model_name.clone());
    let settings = settings_store(cfg, &state.shared.environment);
    let model_cost = Arc::clone(&state.shared.model_cost);
    let service = Service::new(cfg, settings, store, Some(names.collect()), model_cost);
    let layers = ServiceBuilder::new()
        .layer(HandleErrorLayer::new(|_: tower::BoxError| async {
            StatusCode::REQUEST_TIMEOUT
        }))
        .timeout(Duration::from_secs(30));
    Router::new()
        .route("/fallback", post(create))
        .route("/fallback/{model}", get(by_model).delete(by_model))
        .with_state(Arc::new(service))
        .layer(layers)
}
async fn create(State(service): State<Arc<Service>>, body: Bytes) -> Answer {
    let data = parse(&body)?;
    let names = Some(data.fallback_models);
    let result = service.change(&data.model, data.fallback_type, names).await;
    Ok(result.map(Json).into_response())
}
#[derive(Deserialize)]
struct Filter {
    #[serde(default)]
    fallback_type: Kind,
}
async fn by_model(
    State(service): State<Arc<Service>>,
    Path(model): Path<String>,
    method: Method,
    query: Result<Query<Filter>, QueryRejection>,
) -> Answer {
    let Query(filter) = query.map_err(|_error| Invalid::Query)?;
    let result = if method == Method::DELETE {
        service.change(&model, filter.fallback_type, None).await
    } else {
        service.get(&model, filter.fallback_type).await
    };
    Ok(result.map(Json).into_response())
}
