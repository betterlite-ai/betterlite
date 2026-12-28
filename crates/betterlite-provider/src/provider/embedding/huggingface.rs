use super::{
    Call, EmbeddingInput, Error, LogContext, Reply, Tokenizer, convert, header_map, internal,
    refused,
};
use crate::model_hub_dispatch::HubDispatchError;
use crate::model_hub_dispatch::credentials::Globals;
use crate::model_hub_dispatch::embedding::{EmbeddingCall, EmbeddingDeps, embed as dispatch};
use crate::model_hub_dispatch::transport::Pooled;
use betterlite_config::sections::model_hub_credentials::Inner;
use betterlite_openai::huggingface_embedding::error::HuggingfaceEmbeddingError;
use betterlite_openai::huggingface_embedding::response::OrdinaryEncoder;
use std::collections::BTreeMap;

impl OrdinaryEncoder for Tokenizer {
    fn encode_ordinary(&self, text: &str) -> usize {
        self.engine.encode(text).map_or(0, |ids| ids.len())
    }
}

pub(super) async fn embed(call: Call<'_>, log: &mut LogContext<'_, '_>) -> Reply {
    let shared = call.shared;
    let transport = Pooled {
        client: call.client,
    };
    let query = call.deployment.endpoint.query();
    let endpoint = call
        .base
        .map(|base| query.map_or_else(|| base.to_owned(), |suffix| format!("{base}?{suffix}")));
    let keys = Inner::default();
    let mut globals = Globals::from_settings(&keys);
    globals.api_key = shared.credentials.api_key.as_ref();
    let request = EmbeddingCall {
        model: call.model,
        input: call.texts()?,
        api_key: call.deployment.api_key.as_ref(),
        api_base: endpoint.as_deref(),
        headers: &call.headers,
        optional_params: &call.options,
    };
    let env = {
        let live = shared.secrets.environment.lock().await;
        ["HF_API_BASE", "HUGGINGFACE_API_BASE", "HUGGINGFACE_API_KEY"]
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), live.get(name)?.clone())))
            .collect::<BTreeMap<_, _>>()
    };
    let deps = EmbeddingDeps {
        globals: &globals,
        scalar: matches!(call.input, EmbeddingInput::Text(_)),
        environment: &env,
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
fn failure(error: HubDispatchError) -> Error {
    if let HubDispatchError::Embedding(HuggingfaceEmbeddingError::Huggingface(source)) = &error {
        let status = if source.message.contains("Rate limit reached") {
            429
        } else {
            source.status_code
        };
        return header_map(&source.headers)
            .map_or_else(internal, |headers| refused(status, headers));
    }
    internal(error)
}
