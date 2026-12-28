use self::dispatch::azure::Grants;
use self::reply::{envelope, refused};
use super::file_read_route::{FILE_PATH, PROVIDER_FILE_PATH, V1_FILE_PATH};
use super::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use super::vector_file_resolution::{Caller, last_query_value};
use super::vector_file_routes::handlers::Authenticated;
use super::{batch_create_route::failure::pre_call_error, batch_list_route::request::request_body};
use super::{request_intake::IntakeCaller, request_setup};
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::{pre_call::route_type::RouteType, state::ServerState};
use axum::extract::{Path, Request, State};
use axum::{Router, body::Body, http::request::Parts, response::Response, routing::delete};
use betterlite_auth::auth_model_lists::providers::is_declared_provider;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::{api_boundaries::ApiLimits, request_body::RequestBodyInput};
use betterlite_core::api::{file_content_route::ProviderHints, managed_file_routes::admit};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject as Fields;
use betterlite_openai::openai_base_config::Object;
use serde::Deserialize;
use std::{mem, sync::Arc};
use tokio::sync::OnceCell;

pub(crate) mod dispatch;
pub(super) mod native;
mod reply;
mod routing;
mod tests;

pub(crate) struct DeleteState {
    pub(crate) azure: OnceCell<Arc<Grants>>,
    pub(crate) server: Arc<ServerState>,
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[derive(Deserialize)]
struct FilePath {
    rest: String,
    provider: Option<String>,
}
struct Call<'request> {
    state: &'request DeleteState,
    caller: Caller<'request>,
    parts: &'request Parts,
    path: &'request FilePath,
    data: Object,
}
type Failure = Box<ProxyException>;

pub(super) fn validate_provider_path(provider: Option<&str>) -> Result<(), Failure> {
    if let Some(name) = provider
        && !is_declared_provider(name)
    {
        return Err(refused(400, &format!("Unknown file provider '{name}'")));
    }
    Ok(())
}

pub(crate) fn routes(shared: DeleteState) -> Router {
    Router::new()
        .route(FILE_PATH, delete(delete_file))
        .route(V1_FILE_PATH, delete(delete_file))
        .route(PROVIDER_FILE_PATH, delete(delete_file))
        .with_state(Arc::new(shared))
}

async fn delete_file(
    State(state): State<Arc<DeleteState>>,
    authenticated: Authenticated,
    Path(path): Path<FilePath>,
    intake: IntakeCaller,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let id = JsonValue::from(path.rest.as_str());
    let mut call = Call {
        state: &state,
        caller: authenticated.caller(),
        parts: &parts,
        path: &path,
        data: Object::from_iter([("file_id".to_owned(), id)]),
    };
    match Box::pin(call.run(&intake, body)).await {
        Ok(response) => response,
        Err(error) => reply::failure(call, error).await,
    }
}

impl Call<'_> {
    async fn run(&mut self, intake: &IntakeCaller, body: Body) -> Result<Response, Failure> {
        let server = &self.state.server;
        let options = &server.config.sections.file_upload_options;
        let required = options.require_managed_files;
        let admitted = admit(&self.path.rest, self.caller.principal, required);
        admitted.await.map_err(envelope)?;
        let provider = self.provider(body).await?;
        let mut fields = self.prepare(intake).await?;
        let (target, outcome) = routing::resolve(self, &mut fields, &provider).await?;
        if outcome.credentials.is_none() {
            validate_provider_path(self.path.provider.as_deref())?;
        }
        self.data = transcode(&fields).map_err(|error| refused(500, &error))?;
        let result = dispatch::execute(self.state, native::SYSTEM, target, &fields).await?;
        if let Some(model) = outcome.model {
            if let Some(id) = outcome.original_file_id.filter(|value| !value.is_empty()) {
                tracing::debug!("Deleted file using model: {model}, original_id: {id}");
            } else {
                tracing::debug!("Deleted file using model: {model}");
            }
        }
        reply::success(server, self.caller.auth, &self.data, result, &Object::new())
    }

    async fn provider(&self, body: Body) -> Result<String, Failure> {
        let query = self.parts.uri.query();
        let fallback = last_query_value(query, "provider");
        let header = provider_from_headers(&self.parts.headers);
        let hint = provider_from_query(query);
        let path = self.path.provider.as_deref().or(fallback.as_deref());
        let mut hints = ProviderHints {
            path,
            header: header.as_deref(),
            query: hint.as_deref(),
            body: None,
        };
        let decoded;
        let sources = [path, hints.header, hints.query];
        if sources.into_iter().flatten().all(str::is_empty) {
            let cached = self.parts.extensions.get::<RequestBodyInput>();
            decoded = if let Some(parsed) = cached.and_then(|input| input.cached_body.as_ref()) {
                parsed.visible()
            } else {
                let result = request_body(&ApiLimits::default(), body).await;
                let message = "Invalid file request body";
                result.map_err(|reply| refused(reply.status().as_u16(), &message))?
            };
            hints.body = provider_from_body(&decoded);
        }
        let provider = hints.provider().map_err(|error| refused(400, &error))?;
        Ok(provider.to_owned())
    }

    async fn prepare(&mut self, intake: &IntakeCaller) -> Result<Fields, Failure> {
        let input = PreCallInput {
            data: mem::take(&mut self.data),
            request: self.parts,
            key: self.caller.auth,
            route_type: RouteType::FileDelete,
            version: Some(env!("CARGO_PKG_VERSION")),
            model: None,
            skip_guardrails: false,
        };
        match self.state.step.pre_call(input).await {
            Ok(output) => self.data = output.data,
            Err(error) => {
                self.data = error.data;
                return Err(reply::pre_call(pre_call_error(error.failure)));
            }
        }
        let bytes = serde_json::to_vec(&self.data).map_err(|error| refused(500, &error))?;
        let prepared =
            request_setup::prepare(&self.state.server, intake, &bytes).map_err(reply::intake)?;
        self.data = transcode(&prepared.data).map_err(|error| refused(500, &error))?;
        Ok(prepared.data)
    }
}
