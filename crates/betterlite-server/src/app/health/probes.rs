use std::sync::Weak;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, ProbeCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_management::health_probe_modes::response::{
    REGION_HEADER, REMAINING_REQUESTS_HEADER, REMAINING_TOKENS_HEADER,
};
use betterlite_server_ops::health_native_backend::seams::{
    EmbeddingProbeCall, TextCompletionProbeCall,
};
use secrecy::ExposeSecret as _;

use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING};
use crate::state::ServerState;
use crate::state::health::native::unclassified;

pub(crate) struct DirectProbes(pub(crate) Weak<ServerState>);

#[derive(Debug, thiserror::Error)]
#[error("the health probe's server has stopped")]
struct Stopped;

#[async_trait]
impl EmbeddingProbeCall for DirectProbes {
    async fn embed(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        self.dispatch(EMBEDDING, call).await
    }
}

#[async_trait]
impl TextCompletionProbeCall for DirectProbes {
    async fn complete(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        self.dispatch(COMPLETION, call).await
    }
}

impl DirectProbes {
    async fn dispatch(
        &self,
        operation: &str,
        call: ProbeCall,
    ) -> Result<HealthProbeReply, HealthProbeError> {
        let server = self.0.upgrade().ok_or_else(|| unclassified(Stopped))?;
        let calls = router_calls(&server).map_err(unclassified)?;
        let failed = |source: GenericError| HealthProbeError::Backend {
            class: source.class(),
            message: source.to_string(),
            source: Box::new(source),
        };
        let executor = calls
            .call_types
            .executors
            .executor(operation)
            .map_err(failed)?;
        // Without a router stamp ChatTarget resolves the probe's row and ProviderCall dispatches only that deployment.
        let mut args = call.parameters;
        args.shift_remove("model_info");
        if let Some(key) = call.api_key {
            args.insert(
                "api_key".to_owned(),
                Json::Text(key.expose_secret().to_owned()),
            );
        }
        let request = GenericRequest {
            call_type: operation.to_owned(),
            args,
            // AttemptExecutor logs failures to the cooldown service. Only the cycle's health writer may do that.
            logging: None,
            caller: None,
        };
        let outcome = executor.call(request).await.map_err(failed)?;
        Ok(probe_reply(outcome).await)
    }
}

async fn probe_reply(outcome: GenericOutcome) -> HealthProbeReply {
    match outcome {
        GenericOutcome::Json(body) => {
            let Json::Object(fields) = body else {
                return HealthProbeReply::default();
            };
            let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
                return HealthProbeReply::default();
            };
            headers(hidden)
        }
        GenericOutcome::Stream(mut stream) => {
            let reply = headers(&stream.hidden_params());
            stream.close().await;
            reply
        }
        GenericOutcome::Bytes(_) | GenericOutcome::Http(_) => HealthProbeReply::default(),
    }
}

// ProviderCall keeps the upstream headers under their llm_provider- names in additional_headers.
fn headers(hidden: &JsonObject) -> HealthProbeReply {
    let Some(Json::Object(additional)) = hidden.get("additional_headers") else {
        return HealthProbeReply::default();
    };
    let names = [
        REGION_HEADER,
        REMAINING_REQUESTS_HEADER,
        REMAINING_TOKENS_HEADER,
    ];
    let hidden_headers = names
        .into_iter()
        .filter_map(|name| {
            let value = text(additional, &format!("llm_provider-{name}"))?;
            Some((name.to_owned(), value.to_owned()))
        })
        .collect();
    HealthProbeReply { hidden_headers }
}
