use super::{Call, internal, refused, unavailable};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::data_cloud_dispatch::call::EmbeddingCall;
use crate::data_cloud_dispatch::context::EnvironmentSource;
use crate::enterprise_ml_dispatch::embed::{EmbeddingContext, EmbeddingReply, dispatch};
use crate::enterprise_ml_dispatch::sagemaker::{SagemakerDeps, Tokenizer};
use crate::enterprise_ml_dispatch::sap::SystemClock;
use crate::enterprise_ml_dispatch::select::EmbeddingConfig;
use crate::enterprise_ml_dispatch::transport::Pooled;
use crate::prepared::body::convert;
use betterlite_bedrock::sagemaker_runtime::runtime::SagemakerEnvironment;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingResponse};
use betterlite_prompts::arguments::json::Object;

pub(super) async fn embed(
    call: Call<'_>,
    shared: &AnthropicRuntime,
) -> Result<EmbeddingResponse, EmbeddingError> {
    let identity = call.credentials(shared)?;
    let runtime = identity.runtime;
    let region = identity.settings.region_name.clone();
    let transport = Pooled {
        client: call.client,
    };
    let tokenizer = Tokenizer {
        engine: shared.engine.clone(),
    };
    let context = EmbeddingContext {
        env: EnvironmentSource {
            secrets: &shared.secrets.lookup,
            environment: &shared.environment,
        },
        sap_service_key: None,
        transport: &transport,
        clock: &SystemClock,
        sagemaker: SagemakerDeps {
            transport: &transport,
            credentials: &identity,
            environment: SagemakerEnvironment {
                region: region.or_else(|| runtime.endpoints.aws_region.clone()),
                region_name: runtime.endpoints.aws_region_name.clone(),
                session_region: runtime.endpoints.session_region.clone(),
            },
            clock: runtime.credentials.native.clock.clone(),
            counter: &tokenizer,
            encoding: &tokenizer,
            prompts: &shared.prompt_factory,
            timeout: call.deployment.timeout,
            identifier: runtime.sources.clock.next_id,
        },
    };
    send(call, &context).await
}

async fn send(
    call: Call<'_>,
    context: &EmbeddingContext<'_>,
) -> Result<EmbeddingResponse, EmbeddingError> {
    let request = EmbeddingCall {
        model: call.model.to_owned(),
        input: convert(call.input).map_err(internal)?,
        optional_params: call.options,
        litellm_params: Object::new(),
        api_key: call.deployment.api_key.clone(),
        api_base: call.base.map(str::to_owned),
        headers: Some(call.headers),
        timeout: call.deployment.timeout,
    };
    let reply = dispatch(&request, EmbeddingConfig::Sagemaker, context)
        .await
        .map_err(|error| error.status().map_or_else(|| internal(error), refused))?;
    let EmbeddingReply::Sagemaker(answer) = reply else {
        return Err(unavailable(call.deployment));
    };
    convert(answer).map_err(internal)
}
