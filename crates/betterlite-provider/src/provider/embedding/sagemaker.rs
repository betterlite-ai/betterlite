use super::{Call, Object, Reply, Tokenizer, classify, convert, internal, refused, unavailable};
use crate::data_cloud_dispatch::{call::EmbeddingCall, context::EnvironmentSource};
use crate::enterprise_ml_dispatch::embed::{EmbeddingContext, EmbeddingReply, dispatch};
use crate::enterprise_ml_dispatch::{sagemaker::SagemakerDeps, transport::Pooled};
use crate::enterprise_ml_dispatch::{sap::SystemClock, select::EmbeddingConfig};
use betterlite_bedrock::sagemaker_runtime::runtime::SagemakerEnvironment;
use http::HeaderMap;
pub(super) async fn embed(call: Call<'_>) -> Reply {
    let (shared, identity) = (call.shared, call.aws);
    let (runtime, region) = (identity.0, identity.1.region_name.clone());
    let (client, engine) = (call.context.client, shared.engine.clone());
    let transport = Pooled { client };
    let tokenizer = Tokenizer { engine };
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
async fn send(call: Call<'_>, context: &EmbeddingContext<'_>) -> Reply {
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
    let sent = dispatch(&request, EmbeddingConfig::Sagemaker, context).await;
    let reply = sent.map_err(|error| match error.status() {
        Some(status) => {
            let code = classify(call.shared, "sagemaker", status, &error.to_string());
            refused(code, HeaderMap::new())
        }
        None => internal(error),
    })?;
    let EmbeddingReply::Sagemaker(answer) = reply else {
        return Err(unavailable(call.deployment));
    };
    convert(answer).map_err(internal)
}
