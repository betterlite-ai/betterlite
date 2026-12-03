use super::compatible::compatible_chat;
use super::http::{internal_error, llama3_response, send_raw};
use super::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use uuid::Uuid;

impl VertexPartnerHandlers for ProductionHandlers {
    async fn codestral_fim(
        &self,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::codestral_call::execute::CodestralCall;
        use betterlite_openai::codestral_call::log::{
            CallLogger, PostCallLogger, PreCall, StreamPostCall,
        };
        use betterlite_openai::codestral_call::plan::{CodestralRequest, Mode, prepare};
        use betterlite_openai::codestral_records::RecordSource;
        use betterlite_openai::codestral_records::options::CodestralSettings;
        use betterlite_prompts::factory::PromptFactory;
        use betterlite_prompts::factory::hub::{Hub, builtin_entries};

        #[derive(Default)]
        struct Discard;
        impl PostCallLogger for Discard {
            fn post_call(
                &mut self,
                _call: betterlite_openai::codestral_records::reply::PostCall<'_>,
            ) {
            }
        }
        impl CallLogger for Discard {
            fn pre_call(&mut self, _call: PreCall<'_>) {}
            fn stream_post_call(&mut self, _call: StreamPostCall<'_>) {}
        }

        let messages =
            serde_json::from_value(serde_json::to_value(&call.messages).map_err(internal_error)?)
                .map_err(internal_error)?;
        let prompts = PromptFactory {
            cache: Mutex::new(builtin_entries()),
            hub: Hub::Unreachable,
        };
        let settings = CodestralSettings::default();
        let headers = call.headers.clone();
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
        let messages = serde_json::to_value(&call.messages).map_err(internal_error)?;
        let mut body = call.optional_params.clone();
        body.shift_remove(MODEL);
        body.insert(String::from("messages"), messages);
        let response = send_raw(
            &self.client,
            &call.url,
            Value::Object(body),
            &call.access_token,
            &call.headers,
            call.timeout,
        )
        .await?;
        super::http::decode_reply(response)
    }

    async fn openai_like(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        llama3_response(&self.client, call).await
    }

    async fn compatible(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        compatible_chat(
            &self.client,
            &call.messages,
            &call.optional_params,
            &call.model,
            &call.url,
            &call.access_token,
            &call.headers,
            call.timeout,
            true,
        )
        .await
    }

    async fn gemma(&self, call: &EndpointCall) -> Result<VertexPartnerResult, VertexAiError> {
        super::gemma::execute(&self.client, call).await
    }

    async fn model_garden(
        &self,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        let target = betterlite_vertex::model_garden::model_garden_target(
            &betterlite_vertex::model_garden::ModelGardenTargetInput {
                model: &call.model,
                api_base: call.api_base.as_deref(),
                vertex_location: call.vertex_location.as_deref(),
                vertex_project: call.vertex_project.as_deref(),
                resolved_project: &call.access_token.project,
            },
        )
        .map_err(internal_error)?;
        compatible_chat(
            &self.client,
            &call.messages,
            &call.optional_params,
            &target.model,
            &target.api_base,
            &call.access_token.token,
            &call.headers,
            call.timeout,
            false,
        )
        .await
    }

    async fn count_tokens(
        &self,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        let result = super::count::execute(&self.client, call).await?;
        Ok(VertexPartnerResult::Count(Box::new(result)))
    }
}
