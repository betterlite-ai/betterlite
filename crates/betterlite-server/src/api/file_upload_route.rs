mod dispatch;
mod expiry;
mod form;
mod hooks;
mod provider;
mod tests;
use self::form::Form;
use super::managed_file_routes::validate_provider_path;
use super::proxy_endpoint_support::is_known_model;
use super::request_intake::IntakeCaller;
use super::vector_file_resolution::KeyFacts;
use crate::error_body::unauthenticated;
use crate::guardrails::callback_caps::errors::ProxyHookError as Failure;
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::ports::batch::GuardrailsOnlyPreCallPort as BatchPort;
use crate::state::ServerState;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::api::file_azure_storage::Settings as AzureSettings;
use betterlite_core::api::file_upload_options::FileCreationParams;
use betterlite_core::api::file_upload_route::batch::first_model;
use betterlite_core::api::file_upload_route::validation::{
    self, Failure as Validation, validate_batch,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_openai::files::records::{ExpiresAfter, FileObject, FileUpload};
use betterlite_openai::openai_base_config::Object;
use futures_util::future::BoxFuture;
use std::{fmt::Display, sync::Arc};

pub(crate) async fn create(
    State(server): State<Arc<ServerState>>,
    path: Option<Path<String>>,
    caller: IntakeCaller,
    request: Request,
) -> Response {
    let Some(context) = &caller.auth else {
        return unauthenticated();
    };
    let principal = &context.principal;
    let Ok(key) = default_management_auth(principal.source_key.0.as_ref()) else {
        return unauthenticated();
    };
    let (parts, body) = request.into_parts();
    let fields = match form::decode(&parts, body).await {
        Ok(fields) => fields,
        Err(response) => return *response,
    };
    let form = match Form::try_from(&fields) {
        Ok(form) => form,
        Err(response) => return *response,
    };
    let mut call = Call {
        server: &server,
        caller: &caller,
        principal,
        key: &key,
        data: Object::new(),
        azure: parts.extensions.get::<AzureSettings>(),
        guards: parts.extensions.get::<Arc<dyn BatchPort>>(),
    };
    let provider = path.as_ref().map(|Path(name)| name.as_str());
    match Box::pin(run(&mut call, &form, &parts, provider, Call::dispatch)).await {
        Ok(reply) => reply,
        Err(error) => hooks::failure(&mut call, error).await,
    }
}

struct Call<'call> {
    server: &'call ServerState,
    caller: &'call IntakeCaller,
    principal: &'call Principal,
    key: &'call UserAPIKeyAuth,
    data: Object,
    azure: Option<&'call AzureSettings>,
    guards: Option<&'call Arc<dyn BatchPort>>,
}

type Dispatch<'call> = for<'request> fn(
    &'request Call<'call>,
    validation::Checked<'request>,
    &'request str,
    Option<&'request str>,
    Option<ExpiresAfter>,
)
    -> BoxFuture<'request, Result<Option<FileObject>, Failure>>;

async fn run<'call>(
    call: &mut Call<'call>,
    form: &Form<'_>,
    parts: &Parts,
    path: Option<&str>,
    dispatch: Dispatch<'call>,
) -> Result<Response, Failure> {
    let (mut checked, provider) = form.prepare(call, parts, path)?;
    if form.passthrough {
        call.passthrough(form.purpose, &checked.params)?;
    }
    if form.purpose == "batch" {
        let limits = &call.server.config.sections.file_upload_validation;
        let limit = limits.max_batch_file_size_mb;
        let passthrough = form.passthrough;
        let file = checked.file;
        let tasks = &call.server.shared.http.tracker;
        checked.file = tasks
            .spawn_blocking(move || validate_batch(file, limit, passthrough))
            .await
            .map_err(internal)?
            .map_err(validate_error)?;
    }
    call.data = form.data();
    let client = expiry::client(form.parts)?;
    hooks::pre(call, form).await?;
    let scan = hooks::scan(call, &mut checked.file, form).await?;
    let (source, model) = balance(call.server, checked.file).await?;
    checked.file = source;
    let facts: KeyFacts = transcode(call.key).map_err(internal)?;
    let team = facts.team_metadata.as_ref();
    let enforced = team.and_then(|bag| bag.get("enforced_file_expires_after"));
    let expires = expiry::enforce(enforced, client)?;
    tracing::debug!("create_file expires_after: {expires:?}");
    if model.is_none() && checked.params == FileCreationParams::default() {
        validate_provider_path(path).map_err(Failure::Proxy)?;
    }
    let created = dispatch(call, checked, &provider, model.as_deref(), expires).await?;
    hooks::success(call, created, scan.report.as_ref()).await
}

async fn balance(
    server: &ServerState,
    file: FileUpload,
) -> Result<(FileUpload, Option<String>), Failure> {
    let settings = &server.config.sections.file_upload_routing;
    if !settings.batch_loadbalancing {
        return Ok((file, None));
    }
    let tasks = &server.shared.http.tracker;
    let (source, model) = tasks
        .spawn_blocking(move || {
            let model = first_model(&file.data);
            (file, model)
        })
        .await
        .map_err(internal)?;
    let Some(router) = server.shared.router.get() else {
        return Ok((source, None));
    };
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    let known = is_known_model(model.as_deref(), Some(&queries.lookup)).map_err(internal)?;
    Ok((source, model.filter(|_name| known)))
}

fn internal<Problem>(error: Problem) -> Failure
where
    Problem: Display,
{
    Failure::Http {
        status: 500,
        detail: error.to_string(),
    }
}
fn validate_error(error: Validation) -> Failure {
    match error {
        Validation::Proxy(exception) => Failure::Proxy(exception),
        Validation::Request(issue) => Failure::Http {
            status: issue.status(),
            detail: issue.to_string(),
        },
        Validation::Read(source) => internal(source),
    }
}
