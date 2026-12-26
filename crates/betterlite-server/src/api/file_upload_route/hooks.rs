use super::form::Form;
use super::{Call, Failure, expiry, internal, transcode};
use crate::api::{fine_tuning_reply, request_intake};
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::pre_call_hook::pipelines::has_pre_call_guardrails;
use crate::guardrails::pre_call_hook::walk::ports::{PreCallMode, PreCallRequest};
use crate::proxy_logging::ports::batch::{
    BatchHookError, GuardrailsOnlyPreCallAdapter, GuardrailsOnlyPreCallPort,
};
use crate::proxy_logging::state::{FailureCall, ProxyLogging, callbacks, route_hooks};
use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_batch_guardrails::records::BatchGuardrailReport;
use betterlite_core::api::file_upload_route::batch::{Context, Failure as ScanFailure, Scan};
use betterlite_core::api::file_upload_routing::scan::{ScanGate, ScanUploadError};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::call_helpers::metadata::{MetadataSlots, get_or_create_metadata_bucket};
use betterlite_openai::files::records::{FileObject, FileUpload};
use betterlite_openai::openai_base_config::Object;
use futures_util::future::BoxFuture;
use serde::Serialize;
use std::sync::{Arc, PoisonError};

struct Guards(Arc<ProxyLogging>);

impl GuardrailsOnlyPreCallPort for Guards {
    fn has_pre_call_guardrails(&self) -> bool {
        true
    }
    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: Object,
        call_type: CallType,
        _guardrails_only: bool,
    ) -> BoxFuture<'call, Result<Object, BatchHookError>> {
        Box::pin(async move {
            let installed = &self.0.pre_call;
            let hook = installed
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or_else(|| BatchHookError(internal("Pre-call guardrails unavailable")))?;
            let listed = callbacks::callbacks(&self.0).await;
            let request = PreCallRequest {
                call_type: HookCallType::Known(call_type),
                mode: PreCallMode::GuardrailsOnly,
                endpoint_type: EndpointType::OpenAi,
                logging: None,
            };
            let result = hook
                .run(Some(key), Some(data.clone()), &listed, request)
                .await?;
            Ok(result.unwrap_or(data))
        })
    }
}

#[derive(Serialize)]
struct Info<'file> {
    filename: &'file str,
    content_type: Option<&'file str>,
    size: Option<u64>,
}

impl Call<'_> {
    pub(super) async fn guardrails(&self) -> Result<Option<GuardrailsOnlyPreCallAdapter>, Failure> {
        let logging = &self.server.shared.proxy_logging;
        let empty = Object::new();
        let field = |key: &str| self.data.get(key).and_then(JsonValue::as_object);
        let metadata = field("metadata")
            .filter(|map| !map.is_empty())
            .or_else(|| field("litellm_metadata"))
            .unwrap_or(&empty);
        let listed = callbacks::callbacks(logging).await;
        if self.guards.is_none()
            && !has_pre_call_guardrails(&logging.core.capability_cache, metadata, &listed)?
        {
            return Ok(None);
        }
        let hook = GuardrailsOnlyPreCallAdapter {
            port: self
                .guards
                .cloned()
                .unwrap_or_else(|| Arc::new(Guards(Arc::clone(logging)))),
        };
        Ok(Some(hook))
    }
    pub(super) async fn pre(&mut self, form: &Form<'_>) -> Result<(), Failure> {
        let bytes = serde_json::to_vec(&self.data).map_err(internal)?;
        let intake = request_intake::run(self.server, self.caller, &bytes).map_err(|error| {
            Failure::Http {
                status: error.status.as_u16(),
                detail: error.message,
            }
        })?;
        self.data = transcode(&intake.data).map_err(internal)?;
        let info = Info {
            filename: &form.file.filename,
            content_type: form.file.content_type.as_deref(),
            size: form.file.size,
        };
        self.data
            .insert("purpose".to_owned(), JsonValue::from(form.purpose));
        self.data.insert(
            "file".to_owned(),
            serde_json::to_value(info).map_err(internal)?,
        );
        if let Some(replacement) = route_hooks::pre_call_hook(
            &self.server.shared.proxy_logging,
            self.key,
            Some(self.data.clone()),
            HookCallType::Known(CallType::AcreateFile),
            EndpointType::OpenAi,
        )
        .await?
        {
            self.data = replacement;
        }
        self.data.remove("purpose");
        self.data.remove("file");
        Ok(())
    }

    pub(super) async fn scan(
        &mut self,
        file: &mut FileUpload,
        form: &Form<'_>,
    ) -> Result<Scan, Failure> {
        if form.purpose != "batch" {
            return Ok(Scan::default());
        }
        let Some(hook) = self.guardrails().await? else {
            return Ok(Scan::default());
        };
        let context = Context {
            key: self.key,
            gate: ScanGate {
                purpose: form.purpose,
                passthrough: form.passthrough,
                guarded: true,
            },
            hook: &hook,
            tasks: &self.server.shared.http.tracker,
        };
        let mut slots: MetadataSlots = transcode(&self.data).map_err(internal)?;
        let scan = context.scan(file, &mut slots).await.map_err(scan_error)?;
        if scan.report.is_some() {
            let (bucket, fields) = get_or_create_metadata_bucket(&mut slots);
            self.data.insert(
                bucket.key().to_owned(),
                serde_json::to_value(fields).map_err(internal)?,
            );
        }
        Ok(scan)
    }

    pub(super) async fn success(
        &mut self,
        created: Option<FileObject>,
        report: Option<&BatchGuardrailReport>,
    ) -> Result<Response, Failure> {
        let file = created
            .ok_or_else(|| expiry::detail(500, "Failed to create file. Please try again."))?;
        let logging = Arc::clone(&self.server.shared.proxy_logging);
        let field = self.data.get("litellm_call_id");
        let id = field
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        drop(self.server.shared.http.tracker.spawn(async move {
            route_hooks::update_request_status(&logging, &id, RequestStatus::Success).await;
        }));
        let original = serde_json::to_value(&file).map_err(internal)?;
        let answer = route_hooks::post_call_success_hook(
            &self.server.shared.proxy_logging,
            &mut self.data,
            self.key,
            original,
        )
        .await?;
        let replacement = serde_json::from_value::<FileObject>(answer.clone()).ok();
        let hidden = replacement
            .as_ref()
            .and_then(|_file| answer.get("_hidden_params"))
            .and_then(JsonValue::as_object);
        let mut body: Object = transcode(&replacement.unwrap_or(file)).map_err(internal)?;
        if let Some(summary) = report {
            let value = serde_json::to_value(summary).map_err(internal)?;
            body.insert("litellm_batch_guardrail".to_owned(), value);
        }
        let headers = fine_tuning_reply::success_headers(
            env!("CARGO_PKG_VERSION"),
            self.server.config.sections.detailed_timing,
            self.key,
            hidden.unwrap_or(&Object::new()),
            None,
        )
        .map_err(internal)?;
        Ok((headers, Json(body)).into_response())
    }

    pub(super) async fn failure(&mut self, error: Failure) -> Response {
        let path = self.caller.uri.path();
        let hook = FailureCall {
            request_data: &mut self.data,
            error: &error,
            auth: self.key,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: team_id(self.key).map(str::to_owned),
                logged_key_metadata: Object::new(),
            },
            error_type: None,
            route: Some(path),
            traceback: None,
            logging: None,
        };
        let _replacement =
            route_hooks::post_call_failure_hook(&self.server.shared.proxy_logging, hook).await;
        tracing::error!("litellm.proxy.proxy_server.create_file(): Exception occured - {error}");
        let status = match &error {
            Failure::Proxy(exception) => return fine_tuning_reply::exception_response(exception),
            Failure::Http { status, .. } | Failure::GuardrailRaised { status, .. } => *status,
            Failure::Other(_)
            | Failure::ModifyResponse(_)
            | Failure::RejectedRequest { .. }
            | Failure::SensitiveDataRoute(_) => 500,
        };
        let mut exception = batch_error(i64::from(status), &error.to_string());
        exception.error_type = openai_error_type_for(status).to_owned();
        fine_tuning_reply::exception_response(&exception)
    }
}

fn scan_error(error: ScanFailure<BatchHookError>) -> Failure {
    match error {
        ScanFailure::Scan(ScanUploadError::Proxy(exception)) => Failure::Proxy(exception),
        ScanFailure::Scan(ScanUploadError::Raised(raised)) => raised.0,
        ScanFailure::Scan(ScanUploadError::Rejected(reason)) => {
            expiry::detail(400, &reason.to_string())
        }
        other @ (ScanFailure::Scan(ScanUploadError::Scan(_))
        | ScanFailure::Read(_)
        | ScanFailure::Rewrite(_)
        | ScanFailure::Routes(_)
        | ScanFailure::Report(_)) => internal(other),
    }
}
