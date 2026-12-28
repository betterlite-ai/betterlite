use super::{Call, HeaderMap, Reply, Tokenizer, convert, internal, refused};
use crate::enterprise_ml_dispatch::call::signing_params;
use crate::enterprise_ml_dispatch::sagemaker::{SagemakerDeps, SagemakerEmbedding, embedding};
use crate::enterprise_ml_dispatch::transport::Pooled;
use betterlite_bedrock::sagemaker_runtime::runtime::SagemakerEnvironment;
pub(super) async fn embed(call: Call<'_>) -> Reply {
    let shared = call.shared;
    let identity = call.aws;
    let runtime = identity.runtime;
    let region = identity.settings.region_name.clone();
    let client = call.context.client;
    let transport = Pooled { client };
    let engine = shared.engine.clone();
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
        Some(500) => refused(503, HeaderMap::new()),
        Some(status) => refused(status, HeaderMap::new()),
        None => internal(error),
    })?;
    convert(reply).map_err(internal)
}
