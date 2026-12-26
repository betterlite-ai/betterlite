mod dispatch;
mod expiry;
mod form;
mod hooks;
mod provider;
mod tests;
use self::form::Form;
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
    match Box::pin(call.run(&form, &parts, provider, Call::dispatch)).await {
        Ok(reply) => reply,
        Err(error) => call.failure(error).await,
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

impl<'call> Call<'call> {
    async fn run(
        &mut self,
        form: &Form<'_>,
        parts: &Parts,
        path: Option<&str>,
        dispatch: Dispatch<'call>,
    ) -> Result<Response, Failure> {
        let (mut checked, provider) = form.prepare(self, parts, path)?;
        if form.passthrough {
            self.passthrough(form.purpose, &checked.params)?;
        }
        if form.purpose == "batch" {
            let limits = &self.server.config.sections.file_upload_validation;
            let limit = limits.max_batch_file_size_mb;
            let passthrough = form.passthrough;
            let file = checked.file;
            let tasks = &self.server.shared.http.tracker;
            checked.file = tasks
                .spawn_blocking(move || validate_batch(file, limit, passthrough))
                .await
                .map_err(internal)?
                .map_err(validate_error)?;
        }
        self.data = form.data();
        let client = expiry::client(form.parts)?;
        self.pre(form).await?;
        let scan = self.scan(&mut checked.file, form).await?;
        let (source, model) = self.balance(checked.file).await?;
        checked.file = source;
        let facts: KeyFacts = transcode(self.key).map_err(internal)?;
        let enforced = facts
            .team_metadata
            .as_ref()
            .and_then(|bag| bag.get("enforced_file_expires_after"));
        let expires = expiry::enforce(enforced, client)?;
        tracing::debug!("create_file expires_after: {expires:?}");
        let pending = dispatch(self, checked, &provider, model.as_deref(), expires);
        let created = pending.await?;
        self.success(created, scan.report.as_ref()).await
    }
    async fn balance(&self, file: FileUpload) -> Result<(FileUpload, Option<String>), Failure> {
        let settings = &self.server.config.sections.file_upload_routing;
        if !settings.batch_loadbalancing {
            return Ok((file, None));
        }
        let tasks = &self.server.shared.http.tracker;
        let (source, model) = tasks
            .spawn_blocking(move || {
                let model = first_model(&file.data);
                (file, model)
            })
            .await
            .map_err(internal)?;
        let Some(router) = self.server.shared.router.get() else {
            return Ok((source, None));
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        let known = is_known_model(model.as_deref(), Some(&queries.lookup)).map_err(internal)?;
        Ok((source, model.filter(|_name| known)))
    }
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
