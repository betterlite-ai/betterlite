use super::{
    AnthropicRuntime, Call, EmbeddingInput, Error, LogContext, Reply, classify, convert,
    header_map, internal, refused,
};
use crate::model_hub_dispatch::embedding::{EmbeddingCall, EmbeddingDeps, embed as dispatch};
use crate::model_hub_dispatch::{HubDispatchError, credentials::Globals, transport::Pooled};
use betterlite_openai::huggingface_embedding::error::HuggingfaceEmbeddingError;
use betterlite_openai::huggingface_embedding::response::OrdinaryEncoder;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
impl OrdinaryEncoder for Call<'_> {
    fn encode_ordinary(&self, text: &str) -> usize {
        let count = |part: &str| self.shared.engine.encode(part).map_or(0, |ids| ids.len());
        if matches!(self.input, EmbeddingInput::Text(_)) {
            let each = |symbol: char| count(symbol.encode_utf8(&mut [0; 4]));
            return text.chars().map(each).sum();
        }
        count(text)
    }
}
pub(super) async fn embed(call: Call<'_>, log: &mut LogContext<'_, '_>) -> Reply {
    let (shared, client) = (call.shared, call.context.client);
    let transport = Pooled { client };
    let query = call.base.zip(call.deployment.endpoint.query());
    let endpoint = query.map(|(base, suffix)| format!("{base}?{suffix}"));
    let keys = &call.context.config.sections.model_hub_credentials;
    let mut globals = Globals::from_settings(&keys.inner);
    let present = |key: &&SecretString| !key.expose_secret().is_empty();
    globals.huggingface_key = globals.huggingface_key.filter(present);
    globals.api_key = shared.credentials.api_key.as_ref().filter(present);
    let request = EmbeddingCall {
        model: call.model,
        input: call.texts()?,
        api_key: call.deployment.api_key.as_ref().filter(present),
        api_base: endpoint.as_deref().or(call.base),
        headers: &call.headers,
        optional_params: &call.options,
    };
    let live;
    if request.api_key.is_none() && globals.huggingface_key.is_none() {
        let read = shared.secrets.secret_str("HUGGINGFACE_API_KEY");
        live = read.await.map_err(internal)?;
        globals.huggingface_key = live.as_ref();
    }
    let deps = EmbeddingDeps {
        globals: &globals,
        scalar: matches!(call.input, EmbeddingInput::Text(_)),
        environment: &environment(shared).await,
        hub: &transport,
        post: &transport,
        encoder: &call,
        timeout: call.deployment.timeout,
    };
    let sent = dispatch(&request, deps, log).await;
    convert(sent.map_err(|error| failure(shared, error))?).map_err(internal)
}
async fn environment(shared: &AnthropicRuntime) -> BTreeMap<String, String> {
    let live = shared.secrets.environment.lock().await;
    let bases = ["HF_API_BASE", "HUGGINGFACE_API_BASE"];
    let read = |name: &str| Some((name.to_owned(), live.get(name)?.clone()));
    bases.into_iter().filter_map(read).collect()
}
fn failure(shared: &AnthropicRuntime, error: HubDispatchError) -> Error {
    if let HubDispatchError::Embedding(HuggingfaceEmbeddingError::Huggingface(source)) = &error {
        let status = classify(shared, "huggingface", source.status_code, &source.message);
        return header_map(&source.headers)
            .map_or_else(internal, |headers| refused(status, headers));
    }
    internal(error)
}
