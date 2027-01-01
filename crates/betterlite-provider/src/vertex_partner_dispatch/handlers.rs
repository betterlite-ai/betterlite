use super::compatible::{CompatibleStreamBridge, compatible_chat};
use super::http::{convert, llama3_response};
use super::{
    EndpointCall, HandlerCall, ProductionHandlers, VertexPartnerHandlers, VertexPartnerResult,
    claude, count, gemma, logging,
};
use crate::anthropic_dispatch::gateway::runtime::CapabilityCatalogs;
use crate::compatible_chat_call::send::CompatibleChatOutcome;
use crate::model_garden_call::ModelGardenCall;
use crate::model_garden_call::completion as garden_completion;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::partner_openai::gpt_oss::GptOssConfig;
use betterlite_vertex::partner_openai::llama::Llama3Config;
use betterlite_vertex::token_cache::CredentialCache;
use std::collections::BTreeSet;
use std::sync::Arc;
use uuid::Uuid;

impl ProductionHandlers {
    pub fn new(
        credentials: CredentialCache,
        catalogs: Arc<CapabilityCatalogs>,
    ) -> Result<Self, CatalogLookupError> {
        let patterns = CandidatePatterns::new()?;
        Ok(Self {
            patterns,
            catalogs,
            credentials,
        })
    }
}

impl VertexPartnerHandlers for ProductionHandlers {
    async fn codestral_fim(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        super::fim::execute(client, call).await
    }

    async fn claude(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        claude::execute(client, call, self).await
    }

    async fn openai_like(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};

        let requested = &call.optional_params;
        let capabilities = CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        };
        let mut options = Object::new();
        if call.model.contains("gpt-oss") {
            GptOssConfig::map_params(&call.model, requested, &mut options, &capabilities, None);
        } else {
            Llama3Config::map_params(&call.model, requested, &mut options, &capabilities);
        }
        if options.get("stream") == Some(&serde_json::json!(true)) {
            return compatible_chat(client, call, &options, true).await;
        }
        llama3_response(client, call, &options).await
    }

    async fn compatible(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        compatible_chat(client, call, &call.optional_params, false).await
    }

    async fn gemma(
        &self,
        client: &ProxiedClient,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        gemma::execute(client, call).await
    }

    async fn model_garden(
        &self,
        client: &ProxiedClient,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::compatible_line_stream::Mode;
        use indexmap::IndexMap;

        let mut logging = logging::PartnerLogging::new(&call.model)?;
        let env = logging.resources.environment();
        let options: IndexMap<String, Json> = convert(&call.optional_params)?;
        let request = ModelGardenCall {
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
            clock: system_clock,
        };
        match garden_completion(&request, client, &mut logging.state, &env).await? {
            CompatibleChatOutcome::Reply(reply) => {
                Ok(VertexPartnerResult::Chat(Box::new(reply.response)))
            }
            CompatibleChatOutcome::Stream(stream) => Ok(VertexPartnerResult::Stream(
                BridgeStream::Wire(Box::new(CompatibleStreamBridge::new(*stream, None))),
            )),
        }
    }

    async fn count_tokens(
        &self,
        client: &ProxiedClient,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        let result = count::execute(client, call).await?;
        Ok(VertexPartnerResult::Count(Box::new(result)))
    }
}
