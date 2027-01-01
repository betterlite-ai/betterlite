use std::slice;

use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;

use super::{AudioExecutor, clients};
use crate::api::audio_routes::calls::{AudioCallType, text_field};
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::default_keys::{AttemptCall, attempt_deployment};
use crate::server::chat_setup::vertex_embedding::apply_pins;

impl AudioExecutor {
    // get_llm_provider runs per transcription() and speech() call, so each attempt reads its defaults live
    async fn pick(&self, params: &RequestMap) -> Result<ChatDeployment, GenericError> {
        let picked = attempt_deployment(&self.picker, params.clone(), AttemptCall::Audio).await;
        let deployment = picked.and_then(|(ready, arguments)| ready.pick(&arguments));
        deployment.map_err(|error| GenericError::from(error.class))
    }

    pub(super) async fn resolve(
        &self,
        request: &mut GenericRequest,
        call_type: AudioCallType,
    ) -> Result<(ChatDeployment, bool), GenericError> {
        let args = &mut request.args;
        let mut deployment = self.pick(args).await?;
        let shared = text_field(args, "api_base").is_some_and(|base| !base.is_empty())
            && !deployment.api_base.is_empty();
        if call_type == AudioCallType::Speech
            && let Some(Json::Object(fields)) = args.shift_remove(clients::OVERRIDES)
        {
            let switch = text_field(&fields, "custom_llm_provider")
                .filter(|name| !name.is_empty() && *name != Provider::slug(&deployment));
            if !shared && switch.is_some() {
                args.shift_remove("api_key");
                args.shift_remove("extra_headers");
            }
            let native = matches!(
                switch,
                Some("mistral" | "vertex_ai" | "vertex_ai_beta" | "openai")
            );
            args.extend(fields);
            if native {
                args.insert("_betterlite_startup_index".to_owned(), Json::Null);
                deployment = self.pick(args).await?;
            }
        }
        if matches!(Provider::slug(&deployment), "vertex_ai" | "vertex_ai_beta") {
            let mut pins = VertexPins::default();
            pins.deployments.push(PinParams(args.clone()));
            apply_pins(slice::from_mut(&mut deployment), &pins);
        }
        Ok((deployment, shared))
    }
}
