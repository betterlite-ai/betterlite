use super::{Call, Reply, Tokenizer, classify, convert, internal, refused};
use crate::enterprise_ml_dispatch::{
    call::signing_params,
    sagemaker::{SagemakerDeps, SagemakerEmbedding, embedding},
    transport::Pooled,
};
use betterlite_bedrock::sagemaker_runtime::runtime::SagemakerEnvironment;
use http::HeaderMap;
pub(super) async fn embed(call: Call<'_>) -> Reply {
    let (shared, identity) = (call.shared, call.aws);
    let (runtime, region) = (identity.0, identity.1.region_name.clone());
    let (client, engine) = (call.context.client, shared.engine.clone());
    let transport = Pooled { client };
    let tokenizer = Tokenizer { engine };
    let deps = SagemakerDeps {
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
    };
    let request = SagemakerEmbedding {
        model: call.model,
        input: call.input,
        optional_params: &call.options,
        signing: &signing_params(&call.options).map_err(internal)?,
    };
    let sent = embedding(&deps, &request).await;
    let reply = sent.map_err(|error| match error.status() {
        Some(status) => {
            let code = classify(call.shared, "sagemaker", status, &error.to_string());
            refused(code, HeaderMap::new())
        }
        None => internal(error),
    })?;
    convert(reply).map_err(internal)
}
