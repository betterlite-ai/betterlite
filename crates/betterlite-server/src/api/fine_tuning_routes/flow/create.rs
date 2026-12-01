use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::{
    MANAGED_FILE_ID_PREFIX, validate_managed_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;

use super::super::body::decode_fine_tuning_create;
use super::super::body::job::{CreateProvider, FineTuningJobCreate};
use super::super::ports::{TuningError, TuningJob, create_call};
use super::failure::{Failure, raised};
use super::providers;
use super::{
    ATTRIBUTE_ERROR, Flow, HIDDEN_UNIFIED_FILE, INVALID_REQUEST, NONE_TRAINING_FILE, Start,
    VALUE_ERROR, incoming_body, router_missing,
};
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;

pub(crate) async fn run<K: PreCallKey>(start: Start<'_, K>) -> Response {
    let Start {
        state,
        caller,
        key,
        parts,
        body: incoming,
    } = start;
    let bytes = match incoming_body(state.limits.max_json_bytes, incoming).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let request = match decode_fine_tuning_create(&bytes, &state.limits) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let mut flow = Flow {
        state,
        principal: caller.principal,
        auth: caller.auth,
        key,
        parts,
        data: request.data(),
    };
    match flow.create(&request).await {
        Ok(response) => response,
        Err(failure) => flow.refuse(failure).await,
    }
}

impl<K: PreCallKey> Flow<'_, K> {
    async fn create(&mut self, request: &FineTuningJobCreate) -> Result<Response, Failure> {
        self.pre_call(RouteType::CreateFineTuningJob).await?;
        self.validate_files(request).await?;
        let job = self.create_job(request).await?;
        self.job_response(job).await
    }

    async fn validate_files(&mut self, request: &FineTuningJobCreate) -> Result<(), Failure> {
        self.validate_file(Some(&request.training_file)).await?;
        self.validate_file(request.validation_file.as_deref()).await
    }

    async fn validate_file(&mut self, resource_id: Option<&str>) -> Result<(), Failure> {
        let checked = validate_managed_id(
            self.state.require_managed_files,
            resource_id,
            ResourceKind::File,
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

    async fn create_job(&mut self, request: &FineTuningJobCreate) -> Result<TuningJob, Failure> {
        if !request.training_file.is_empty() {
            let unified =
                is_base64_encoded_unified_id(&request.training_file, MANAGED_FILE_ID_PREFIX);
            if let Some(unified_id) = unified {
                return self.resolved_create(&unified_id).await;
            }
        }
        match request.provider {
            Some(provider) => self.sdk_create(provider).await,
            None => Err(Failure::Refused(raised(
                VALUE_ERROR,
                String::from(INVALID_REQUEST),
            ))),
        }
    }

    async fn resolved_create(&mut self, unified_id: &str) -> Result<TuningJob, Failure> {
        let Some(executor) = self.state.resolved.as_deref() else {
            return Err(router_missing());
        };
        let Some(mut job) = executor
            .create(&self.data, unified_id)
            .await
            .map_err(Failure::Refused)?
        else {
            return Err(Failure::Refused(raised(
                ATTRIBUTE_ERROR,
                String::from(NONE_TRAINING_FILE),
            )));
        };
        job.job.training_file = unified_id.to_owned();
        job.hidden.insert(
            String::from(HIDDEN_UNIFIED_FILE),
            JsonValue::String(unified_id.to_owned()),
        );
        Ok(job)
    }

    async fn sdk_create(&mut self, provider: CreateProvider) -> Result<TuningJob, Failure> {
        providers::overlay(
            self.state.providers.as_ref(),
            Some(provider.as_str()),
            &mut self.data,
        )
        .map_err(Failure::Refused)?;
        let call = create_call(&self.data).map_err(Failure::Refused)?;
        let Some(job) = self
            .state
            .sdk
            .create(&call)
            .await
            .map_err(Failure::Refused)?
        else {
            return Err(Failure::Refused(raised(
                VALUE_ERROR,
                String::from(INVALID_REQUEST),
            )));
        };
        Ok(job)
    }
}
