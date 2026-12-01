use axum::body::Body;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::{
    MANAGED_FILE_ID_PREFIX, validate_managed_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::body::query::{ReadProvider, retrieve_query};
use super::super::ports::{TuningError, TuningJob, retrieve_call};
use super::failure::{Failure, raised};
use super::providers;
use super::{
    ATTRIBUTE_ERROR, Flow, HIDDEN_UNIFIED_JOB, NONE_HIDDEN, Start, incoming_body, invalid_request,
    router_missing,
};
use crate::api::request_payload::{RequestJson, request_json};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;

pub(crate) async fn run<K: PreCallKey>(start: Start<'_, K>, job_id: &str) -> Response {
    let query_provider = match retrieve_query(start.parts.uri) {
        Ok(provider) => provider,
        Err(error) => return error.into_response(),
    };
    let Start {
        state,
        caller,
        key,
        parts,
        body: incoming,
    } = start;
    let mut flow = Flow {
        state,
        principal: caller.principal,
        auth: caller.auth,
        key,
        parts,
        data: initial_data(job_id),
    };
    match flow.retrieve(job_id, query_provider, incoming).await {
        Ok(response) => response,
        Err(failure) => flow.refuse(failure).await,
    }
}

fn initial_data(job_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    data.insert(
        String::from("fine_tuning_job_id"),
        JsonValue::String(job_id.to_owned()),
    );
    data
}

// the body's provider wins when it is a non-empty string, then the validated query parameter
fn selector(
    request: &RequestJson,
    query_provider: Option<ReadProvider>,
) -> Result<Option<String>, Failure> {
    let body_provider = match request {
        RequestJson::Object(object) => object
            .get("custom_llm_provider")
            .and_then(JsonValue::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        RequestJson::NonObject(kind) => {
            return Err(Failure::Refused(raised(
                ATTRIBUTE_ERROR,
                format!("'{kind}' object has no attribute 'get'"),
            )));
        }
    };
    Ok(body_provider.or_else(|| query_provider.map(|provider| provider.as_str().to_owned())))
}

impl<K: PreCallKey> Flow<'_, K> {
    async fn retrieve(
        &mut self,
        job_id: &str,
        query_provider: Option<ReadProvider>,
        incoming: Body,
    ) -> Result<Response, Failure> {
        self.validate_job(job_id).await?;
        self.pre_call(RouteType::RetrieveFineTuningJob).await?;
        let bytes = match incoming_body(self.state.limits.max_json_bytes, incoming).await {
            Ok(bytes) => bytes,
            Err(response) => return Err(Failure::Response(Box::new(response))),
        };
        let request = request_json(
            self.parts,
            &bytes,
            &self.state.request_body,
            &self.state.limits,
        )
        .map_err(Failure::Response)?;
        let selector = selector(&request, query_provider)?;
        let unified = is_base64_encoded_unified_id(job_id, MANAGED_FILE_ID_PREFIX);
        if let Some(unified_id) = unified {
            let job = self.resolved_job(&unified_id).await?;
            return self.job_response(job).await;
        }
        let Some(selector) = selector else {
            return Err(Failure::Refused(invalid_request()));
        };
        let job = self.sdk_job(&selector).await?;
        self.job_response(job).await
    }

    async fn validate_job(&mut self, job_id: &str) -> Result<(), Failure> {
        let checked = validate_managed_id(
            self.state.require_managed_files,
            Some(job_id),
            ResourceKind::FineTuningJob,
            self.state.managed_files.as_deref(),
            self.principal,
        )
        .await;
        checked.map_err(|error| {
            Failure::Refused(TuningError::Http {
                status: error.status(),
                detail: error.to_string(),
            })
        })
    }

    async fn resolved_job(&mut self, unified_id: &str) -> Result<TuningJob, Failure> {
        let Some(executor) = self.state.resolved.as_deref() else {
            return Err(router_missing());
        };
        let Some(mut job) = executor
            .retrieve(&self.data, unified_id)
            .await
            .map_err(Failure::Refused)?
        else {
            return Err(Failure::Refused(raised(
                ATTRIBUTE_ERROR,
                String::from(NONE_HIDDEN),
            )));
        };
        job.hidden.insert(
            String::from(HIDDEN_UNIFIED_JOB),
            JsonValue::String(unified_id.to_owned()),
        );
        Ok(job)
    }

    async fn sdk_job(&mut self, selector: &str) -> Result<TuningJob, Failure> {
        providers::overlay(
            self.state.providers.as_ref(),
            Some(selector),
            &mut self.data,
        )
        .map_err(Failure::Refused)?;
        let call = retrieve_call(&self.data).map_err(Failure::Refused)?;
        let Some(job) = self
            .state
            .sdk
            .retrieve(&call)
            .await
            .map_err(Failure::Refused)?
        else {
            return Err(Failure::Refused(invalid_request()));
        };
        Ok(job)
    }
}
