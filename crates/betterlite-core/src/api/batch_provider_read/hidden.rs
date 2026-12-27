use betterlite_openai::batches::records::BatchObject;
use serde::{Deserialize, Serialize};

const OPENAI_DEFAULT_BASE: &str = "https://api.openai.com";
const XAI_DEFAULT_BASE: &str = "https://api.x.ai/v1";

// what a finished call hands LiteLLMBatch._hidden_params: the provider, the model and the base the caller's kwargs name
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HiddenParams {
    pub llm_provider: String,
    pub model_id: Option<String>,
    pub litellm_model_name: Option<String>,
    pub api_base: Option<String>,
}

impl HiddenParams {
    #[must_use]
    pub fn new(provider: &str, model: Option<&str>, given_api_base: Option<&str>) -> Self {
        Self {
            llm_provider: provider.to_owned(),
            // LiteLLM takes model_id from model_info.id, which the caller writes into this key after the call
            model_id: None,
            litellm_model_name: model.map(str::to_owned),
            api_base: hidden_api_base(provider, model, given_api_base),
        }
    }
}

// set_hidden_params reports get_api_base over the call's own kwargs; xai is only ever passed explicitly, while openai is also the facade's default and resolves nothing without a model
fn hidden_api_base(provider: &str, model: Option<&str>, given: Option<&str>) -> Option<String> {
    if let Some(api_base) = given {
        return Some(api_base.to_owned());
    }
    match (provider, model) {
        ("openai", Some(_)) => Some(String::from(OPENAI_DEFAULT_BASE)),
        ("xai", _) => Some(String::from(XAI_DEFAULT_BASE)),
        _ => None,
    }
}

// The batch the provider answered with, plus the metadata LiteLLM hangs on the result it hands back.
#[derive(Debug, Serialize)]
pub struct BatchAnswer<'batch> {
    #[serde(flatten)]
    pub batch: &'batch BatchObject,
    #[serde(rename = "_hidden_params")]
    pub hidden_params: HiddenParams,
}
