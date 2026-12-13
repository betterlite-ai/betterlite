use crate::openai_base_config::Object;
use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct MistralEmbeddingConfig(Object);

impl MistralEmbeddingConfig {
    pub const SUPPORTED_PARAMS: [&'static str; 1] = ["encoding_format"];

    // betterlite-core's xai_mistral tests drive this mapping, and cargo-mutants runs only this package's tests
    #[cfg_attr(test, mutants::skip)]
    pub fn map_openai_params(request: &Object, target: &mut Object) {
        for name in Self::SUPPORTED_PARAMS {
            if let Some(value) = request.get(name) {
                target.insert(name.to_owned(), value.clone());
            }
        }
    }
}
