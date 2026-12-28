use super::{Call, internal, refused};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::azure_dispatch::call::Composition;
use crate::enterprise_ml_dispatch::sagemaker::Tokenizer;
use crate::model_hub_dispatch::HubDispatchError;
use crate::model_hub_dispatch::credentials::Globals;
use crate::model_hub_dispatch::embedding::{EmbeddingCall, EmbeddingDeps, embed as dispatch};
use crate::model_hub_dispatch::transport::Pooled;
use crate::prepared::body::convert;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingResponse};
use betterlite_openai::huggingface_embedding::error::HuggingfaceEmbeddingError;
use betterlite_openai::huggingface_embedding::response::OrdinaryEncoder;
use std::collections::BTreeMap;

impl OrdinaryEncoder for Tokenizer {
    fn encode_ordinary(&self, text: &str) -> usize {
        self.engine.encode(text).map_or(0, |ids| ids.len())
    }
}

pub(super) async fn embed(
    call: Call<'_>,
    shared: &AnthropicRuntime,
    settings: &Composition,
    log: &mut LogContext<'_, '_>,
) -> Result<EmbeddingResponse, EmbeddingError> {
    let transport = Pooled {
        client: call.client,
    };
    let key = settings.secret("HUGGINGFACE_API_KEY");
    let globals = Globals {
        huggingface_key: key.as_ref(),
        api_key: settings.globals.api_key.as_ref(),
        replicate_key: None,
        predibase_key: None,
        predibase_tenant_id: None,
        api_base: None,
        headers: None,
        custom_prompt_dict: None,
    };
    let request = EmbeddingCall {
        model: call.model,
        input: call.texts()?,
        api_key: call.deployment.api_key.as_ref(),
        api_base: call.base,
        headers: &call.headers,
        optional_params: &call.options,
    };
    let deps = EmbeddingDeps {
        globals: &globals,
        environment: &environment(shared).await,
        hub: &transport,
        post: &transport,
        encoder: &Tokenizer {
            engine: shared.engine.clone(),
        },
        timeout: call.deployment.timeout,
    };
    let reply = dispatch(&request, deps, log).await.map_err(failure)?;
    convert(reply).map_err(internal)
}

async fn environment(shared: &AnthropicRuntime) -> BTreeMap<String, String> {
    let live = shared.secrets.environment.lock().await;
    ["HF_API_BASE", "HUGGINGFACE_API_BASE", "HUGGINGFACE_API_KEY"]
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), live.get(name)?.clone())))
        .collect()
}
fn failure(error: HubDispatchError) -> EmbeddingError {
    if let HubDispatchError::Embedding(HuggingfaceEmbeddingError::Huggingface(source)) = &error {
        return refused(source.status_code);
    }
    internal(error)
}
