use super::compatible::{CompatibleStreamBridge, compatible_chat};
use super::http::{internal_error, llama3_response};
use super::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use uuid::Uuid;

impl VertexPartnerHandlers for ProductionHandlers {
    async fn codestral_fim(
        &self,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::codestral_call::execute::CodestralCall;
        use betterlite_openai::codestral_call::log::{CallLogger, PreCall, StreamPostCall};
        use betterlite_openai::codestral_call::plan::{CodestralRequest, Mode, prepare};
        use betterlite_openai::codestral_records::RecordSource;
        use betterlite_openai::codestral_records::options::CodestralSettings;
        use betterlite_openai::codestral_records::reply::{PostCall, PostCallLogger};
        use betterlite_prompts::factory::PromptFactory;
        use betterlite_prompts::factory::hub::{Hub, builtin_entries};

        #[derive(Default)]
        struct Discard;
        impl PostCallLogger for Discard {
            fn post_call(&mut self, _call: PostCall<'_>) {}
        }
        impl CallLogger for Discard {
            fn pre_call(&mut self, _call: PreCall<'_>) {}
            fn stream_post_call(&mut self, _call: StreamPostCall<'_>) {}
        }

        let messages: Vec<betterlite_prompts::builtin::Message> =
            serde_json::from_value(serde_json::to_value(&call.messages).map_err(internal_error)?)
                .map_err(internal_error)?;
        let prompts = PromptFactory {
            cache: Mutex::new(builtin_entries()),
            hub: Hub::Unreachable,
        };
        let settings = CodestralSettings::default();
        let headers = BTreeMap::new();
        let request = CodestralRequest {
            api_key: Some(&call.access_token),
            headers: &headers,
            model: &call.model,
            messages: &messages,
            api_base: Some(&call.url),
            custom_prompts: &BTreeMap::new(),
            optional_params: &call.optional_params,
            settings: &settings,
            mode: Mode::Async,
            timeout: call.timeout.unwrap_or(self.client.limits.read_timeout),
        };
        let mut logger = Discard;
        let plan = prepare(&request, &prompts, chrono::Utc::now(), &mut logger)
            .await
            .map_err(internal_error)?;
        let source = RecordSource {
            id: Uuid::new_v4(),
            created: betterlite_openai::compatible_wire::system_clock(),
        };
        let reply = CodestralCall {
            client: self.client.clone(),
        }
        .complete(&plan, source, &mut logger)
        .await
        .map_err(|error| VertexAiError {
            status_code: error.status_code().unwrap_or(500),
            message: error.to_string(),
            headers: None,
        })?;
        Ok(VertexPartnerResult::Text(Box::new(reply)))
    }

    async fn claude(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        claude::execute(&self.client, call).await
    }

    async fn openai_like(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};

        let requested: Object = serde_json::from_value(Value::Object(call.optional_params.clone()))
            .map_err(internal_error)?;
        let capabilities = CatalogCapabilities {
            chat_models: Default::default(),
            text_models: Default::default(),
        };
        let mut options = Object::new();
        if call.model.contains("gpt-oss") {
            betterlite_vertex::partner_openai::gpt_oss::GptOssConfig::map_params(
                &call.model,
                &requested,
                &mut options,
                &capabilities,
                None,
            );
        } else {
            betterlite_vertex::partner_openai::llama::Llama3Config::map_params(
                &call.model,
                &requested,
                &mut options,
                &capabilities,
            );
        }
        if matches!(options.get("stream"), Some(Value::Bool(true))) {
            return compatible_chat(
                &self.client,
                &call.messages,
                &options,
                &call.model,
                &call.url,
                &call.access_token,
                &call.headers,
                call.timeout,
                false,
                true,
            )
            .await;
        }
        llama3_response(&self.client, call, &options).await
    }

    async fn compatible(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        compatible_chat(
            &self.client,
            &call.messages,
            &call.optional_params,
            &call.model,
            &call.url,
            &call.access_token,
            &BTreeMap::new(),
            call.timeout,
            true,
            false,
        )
        .await
    }

    async fn gemma(&self, call: &EndpointCall) -> Result<VertexPartnerResult, VertexAiError> {
        gemma::execute(&self.client, call).await
    }

    async fn model_garden(
        &self,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::compatible_line_stream::Mode;
        use indexmap::IndexMap;

        let mut logging = logging::PartnerLogging::new(&call.model)?;
        let env = logging.environment()?;
        let options: IndexMap<String, betterlite_models::decisions::Json> =
            serde_json::from_value(serde_json::Value::Object(call.optional_params.clone()))
                .map_err(internal_error)?;
        let request = crate::model_garden_call::ModelGardenCall {
            model: &call.model,
            messages: &call.messages,
            optional_params: &options,
            api_base: call.api_base.as_deref(),
            vertex_location: call.vertex_location.as_deref(),
            vertex_project: call.vertex_project.as_deref(),
            resolved_project: &call.access_token.project,
            access_token: &call.access_token.token,
            timeout: call.timeout,
            mode: Mode::Async,
            identifier: Uuid::new_v4,
            clock: betterlite_openai::compatible_wire::system_clock,
        };
        match crate::model_garden_call::completion(&request, &self.client, &mut logging.state, &env)
            .await?
        {
            crate::compatible_chat_call::send::CompatibleChatOutcome::Reply(reply) => {
                Ok(VertexPartnerResult::Chat(Box::new(reply.response)))
            }
            crate::compatible_chat_call::send::CompatibleChatOutcome::Stream(stream) => {
                Ok(VertexPartnerResult::Stream(BridgeStream::Wire(Box::new(
                    CompatibleStreamBridge::new(*stream, None),
                ))))
            }
        }
    }

    async fn count_tokens(
        &self,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        let result = count::execute(&self.client, call).await?;
        Ok(VertexPartnerResult::Count(Box::new(result)))
    }
}
