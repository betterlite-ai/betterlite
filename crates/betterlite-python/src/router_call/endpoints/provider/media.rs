use super::{Calls, GenericError, Input, Json, convert};
use async_trait::async_trait;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_core::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_core::operation::moderation::{
    ModerationCall, ModerationCallInput, ModerationFailure, ModerationResult, route_error,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::image_generation::call::ImageGenerationCall as Image;
use betterlite_openai::image_generation::error::ImageGenerationFailure;
use betterlite_openai::image_generation::family::select_image_family;
use betterlite_openai::image_generation::logging::{
    ImageGenerationLogger, PostCallRecord, PreCallRecord,
};
use betterlite_openai::image_generation::request::{
    begin_image_generation, finish_image_generation, send_image_generation,
};
use betterlite_openai::{embedding, moderation_execution};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::FailureCause;

pub(super) fn body(kind: &Input, mut args: RequestMap) -> Result<RequestMap, GenericError> {
    let extra: Option<RequestMap> = match kind {
        Input::Embed => convert(&args.shift_remove("extra_body"))?,
        Input::Moderate => None,
    };
    let mut fields = extra.unwrap_or_default();
    let config = "model timeout organization base_url deployment_id api_type drop_params additional_drop_params";
    for (key, value) in args {
        let name = key.as_str();
        if value == Json::Null || config.split_whitespace().any(|field| field == name) {
            continue;
        }
        let transport = matches!(
            name,
            "extra_headers" | "default_headers" | "extra_query" | "headers"
        );
        if !transport && is_litellm_owned_kwarg(name) {
            continue;
        }
        if transport || (matches!(kind, Input::Moderate) && name != "input") {
            return Err(GenericError::from(FailureCause::Argument {
                key,
                expected: "a supported provider parameter",
            }));
        }
        fields.insert(key, value);
    }
    Ok(fields)
}

#[async_trait]
impl EmbeddingCall for Calls {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        let result = embedding::send(&self.0.executor, &call.deployment, call.request).await?;
        Ok(EmbeddingResult {
            response: result.response,
            upstream_time: result.upstream_time,
            upstream_headers: result.upstream.headers,
        })
    }
}

#[async_trait]
impl ModerationCall for Calls {
    async fn moderate(
        &self,
        call: ModerationCallInput<'_>,
    ) -> Result<ModerationResult, ModerationFailure> {
        let result = moderation_execution::send(&self.0.executor, &call.deployment, call.request)
            .await
            .map_err(|error| route_error(&error, &self.0.executor.redactor))?;
        Ok(ModerationResult {
            response: result.response,
            upstream_time: result.upstream_time,
            upstream_headers: result.upstream.headers,
        })
    }
}

struct Silent;
impl ImageGenerationLogger for Silent {
    fn pre_call(&mut self, _record: PreCallRecord) -> Result<(), PrePostError> {
        Ok(())
    }
    fn post_call(&mut self, _record: PostCallRecord) {}
}

#[async_trait]
impl ImageGenerationCall for Calls {
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &RequestMap,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        let Provider::OpenAi { model } = deployment.provider else {
            let message = "unsupported image provider";
            return Err(ImageRouteFailure::plain(400, None, message));
        };
        let supported = select_image_family(&model).supported_params();
        let mut options = optional_params.clone();
        options.retain(|key, _| {
            supported.contains(&key.as_str())
                || matches!(key.as_str(), "extra_headers" | "extra_body" | "extra_query")
        });
        let input = Image {
            model,
            prompt: prompt.to_owned(),
            optional_params: options,
            api_key: deployment.api_key,
            api_base: Some(deployment.api_base),
            organization: deployment.organization,
            timeout: deployment.timeout,
            headers: None,
            delegate_async: true,
            now_seconds: self.1.now().timestamp(),
        };
        let failure = |error: ImageGenerationFailure| {
            ImageRouteFailure::plain(error.status().unwrap_or(500), None, &error.to_string())
        };
        let prepared = begin_image_generation(input, &mut Silent).map_err(failure)?;
        let sent = send_image_generation(&prepared, &self.0.executor.client).await;
        let result = finish_image_generation(&prepared, sent, &mut Silent).map_err(failure)?;
        let body = convert(&result.reply)
            .map_err(|error| ImageRouteFailure::plain(500, None, &error.to_string()))?;
        Ok(ImageGenerationResult {
            body,
            reply: result.reply,
        })
    }
}
