use std::{mem, sync::Arc};

use axum::http::header::CONTENT_LENGTH;
use axum::response::Response;
use betterlite_error::envelope::WireField;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{CatalogTables, ProviderIdentity, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;

use super::{Selection, failure};
use crate::api::responses_read_routes::error::failure_response;
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::state::ServerState;

impl Selection {
    // B080 publishes the selected deployment id after polling the first frame.
    pub(in crate::api::cursor_responses_compat) fn bind(
        &mut self,
        answer: &mut Response,
        server: &ServerState,
        model: &str,
    ) {
        let Some(id) = answer
            .headers()
            .get("x-litellm-model-id")
            .and_then(|value| value.to_str().ok())
        else {
            return;
        };
        // A first-frame failure in a mixed group became JSON before the deployment was known.
        let Self::FirstError(fields) = mem::replace(self, Self::Deployment(id.to_owned())) else {
            return;
        };
        let (message, metadata) = failure::classify(&fields, self, server, model);
        let failure = ProviderFailure {
            message,
            status: metadata.status_code,
            error_type: metadata.error_type,
            param: metadata.param,
            code: WireField::Text(metadata.status_code.to_string()),
        };
        let mut corrected = failure_response(&failure, None);
        answer.headers_mut().remove(CONTENT_LENGTH);
        corrected.headers_mut().extend(answer.headers().clone());
        *answer = corrected;
    }

    // Before the first byte a model group can identify the provider only if its deployments agree.
    pub(super) fn provider(&self, server: &ServerState, model: &str) -> Option<ProviderIdentity> {
        let tables = CatalogTables::new(Arc::clone(&server.shared.model_cost));
        let snapshot = tables.model_cost.load();
        let mut context = tables.context(&snapshot);
        context.environment = &server.shared.environment;
        context.globals = GlobalCredentials::from(&server.config);
        let declared = &server.config.sections.provider_resolution.deployments;
        let provider = |(index, deployment): (usize, &ChatDeployment)| {
            let request = ResolutionRequest {
                model: &deployment.litellm_model,
                custom_llm_provider: declared.get(index).and_then(Option::as_deref),
                api_base: Some(&deployment.api_base),
                api_key: deployment.api_key.as_ref(),
            };
            resolve(&request, &context)
                .ok()
                .map(|resolved| resolved.provider)
        };
        let mut deployments = server.executor.deployments.iter().enumerate();
        if let Self::Deployment(id) = self {
            return deployments
                .find(|(_, row)| row.model_id == *id)
                .and_then(provider);
        }
        let mut group = deployments.filter(|(_, row)| row.model_group == model);
        let first = provider(group.next()?)?;
        group
            .all(|row| provider(row).as_ref() == Some(&first))
            .then_some(first)
    }
}
