use super::branches::Answer;
use super::{Call, VERSION};
use crate::api::batch_create_route::failure::raised;
use crate::api::batch_create_route::reply::BatchReply;
use crate::api::fine_tuning_reply::exception_response;
use crate::api::fine_tuning_routes::ports::{TuningError, caught};
use crate::api::proxy_endpoint_support::handle_exception_on_proxy;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::{FailureCall, route_hooks};
use axum::Json;
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_managed_records::lookup::ManagedFileRows;
use betterlite_core::api::batch_managed_records::{
    BatchFileIds, BatchManagedRecords, BatchManagedRecordsInput, BatchManagedRecordsResult,
    ScheduledJob, ScheduledJobs,
};
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_openai::openai_base_config::Object as JsonMap;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

const CALL_ID: &str = "litellm_call_id";

pub(super) struct NoPoller;
impl ScheduledJobs for NoPoller {
    fn scheduled_job(&self, _name: &str) -> Option<ScheduledJob<'_>> {
        None
    }
}

impl Call<'_> {
    pub(super) async fn update_cancel(
        &self,
        ids: &BatchReadIds,
        answer: &Answer,
    ) -> BatchManagedRecordsResult {
        // B1041's absent managed_files hook short-circuits before the operation label or database is read.
        let records: BatchManagedRecords<ManagedFileRows<'_>, NoPoller> = BatchManagedRecords {
            files: None,
            scheduler: None,
            settings: self.route.server.config.sections.batch_managed_records,
        };
        let batch = &answer.batch;
        let update = BatchManagedRecordsInput::DatabaseUpdate {
            batch_id: Some(self.batch_id.to_owned()),
            unified_batch_id: ids.unified_batch_id.clone(),
            files: BatchFileIds {
                input_file_id: Some(batch.input_file_id.clone()),
                output_file_id: batch.output_file_id.clone(),
                error_file_id: batch.error_file_id.clone(),
            },
        };
        records.run(&update).await
    }

    pub(super) async fn success(
        &self,
        ids: &BatchReadIds,
        data: &mut JsonMap,
        answer: Answer,
    ) -> Result<Response, TuningError> {
        let _updated = self.update_cancel(ids, &answer).await;
        let server = &self.route.server;
        let reply = BatchReply {
            server,
            key: self.key,
            parts: self.parts,
        };
        let batch = transcode(&answer.batch).map_err(|error| raised(&error, None))?;
        let mut body = reply.hooked(data, batch).await?;
        let call_id = data
            .get(CALL_ID)
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        self.record_success(call_id).await;
        let mut hidden = answer.hidden;
        if let JsonValue::Object(fields) = &mut body {
            if let Some(JsonValue::Object(replacement)) = fields.remove("_hidden_params") {
                hidden = replacement;
            }
        } else {
            hidden.clear();
        }
        let headers = self.headers(data, &hidden)?;
        Ok((headers, Json(body)).into_response())
    }

    async fn record_success(&self, call_id: &str) {
        let logging = &self.route.server.shared.proxy_logging;
        if let Some(tasks) = self.parts.extensions.get::<TaskTracker>() {
            let service = Arc::clone(logging);
            let id = call_id.to_owned();
            let _task = tasks.spawn(async move {
                route_hooks::update_request_status(&service, &id, RequestStatus::Success).await;
            });
        } else {
            route_hooks::update_request_status(logging, call_id, RequestStatus::Success).await;
        }
    }

    fn headers(&self, data: &JsonMap, hidden: &JsonMap) -> Result<HeaderMap, TuningError> {
        let key = KeyHeaderView::from_key(self.key).map_err(|error| raised(&error, None))?;
        let text = |name: &str| {
            hidden
                .get(name)
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let input = CustomHeadersInput {
            model_region: Some(key.allowed_model_region.clone().unwrap_or_default()),
            key,
            request_data: data.clone(),
            call_id: None,
            model_id: Some(text("model_id")),
            cache_key: Some(text("cache_key")),
            api_base: Some(text("api_base")),
            version: Some(VERSION.to_owned()),
            response_cost: None,
            hidden_params: JsonMap::new(),
            fastest_batch: None,
            timeout: None,
            logging: None,
            read_timing_from_logging: true,
            extra: Vec::new(),
        };
        Ok(custom_headers(
            &input,
            self.route.server.config.sections.detailed_timing,
        ))
    }

    pub(super) async fn failure(&self, error: TuningError, mut data: JsonMap) -> Response {
        let original = match &error {
            TuningError::Proxy(proxy) => ProxyHookError::Proxy(proxy.clone()),
            TuningError::Http { status, detail } => ProxyHookError::Http {
                status: *status,
                detail: detail.clone(),
            },
            TuningError::Raised { message, .. } => ProxyHookError::Other(message.clone()),
        };
        let path = self.parts.uri.path();
        let call = FailureCall {
            auth: self.key,
            request_data: &mut data,
            error: &original,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: team_id(self.key).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            route: Some(path),
            error_type: None,
            traceback: None,
            logging: None,
        };
        let server = &self.route.server;
        let _replacement =
            route_hooks::post_call_failure_hook(&server.shared.proxy_logging, call).await;
        let call_id = data.get(CALL_ID).and_then(JsonValue::as_str);
        tracing::error!(litellm_call_id = call_id, "batch cancellation failed");
        let mapped = handle_exception_on_proxy(
            caught(&error),
            call_id,
            &*server.proxy_diagnostics.notices,
            None,
        );
        exception_response(&mapped)
    }
}
