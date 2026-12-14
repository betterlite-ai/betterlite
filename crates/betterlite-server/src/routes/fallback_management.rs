use super::{Duration, HandleErrorLayer, ServiceBuilder};
use crate::app::spend::cli_writer_store;
use crate::router_settings::view::settings_store;
use crate::routing::fallback_management::{Invalid, parse};
use crate::state::ServerState;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::Result as HttpResult;
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_server_ops::fallback_management::{Kind, Reply, Repository, Service};
use serde::Deserialize;
use std::sync::Arc;
pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let config = &state.config;
    let store = if config.sections.model_patch.store_model_in_db {
        cli_writer_store(state).map(|writer| -> Arc<dyn Repository> { writer })
    } else {
        None
    };
    let service = Service::new(config, settings_store(config), store);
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
async fn create(State(service): State<Arc<Service>>, body: Bytes) -> HttpResult<Json<Reply>> {
    let data = parse(&body)?;
    let kind = data.fallback_type;
    let names = Some(data.fallback_models);
    Ok(Json(service.change(&data.model, kind, names).await?))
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
) -> HttpResult<Json<Reply>> {
    let Query(filter) = query.map_err(|_error| Invalid::Query)?;
    let result = if method == Method::DELETE {
        service.change(&model, filter.fallback_type, None).await
    } else {
        service.get(&model, filter.fallback_type).await
    };
    Ok(Json(result?))
}
