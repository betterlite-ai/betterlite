use std::collections::BTreeMap;

use betterlite_config::sections::bedrock_invoke_request::values::CohereValues as ChatValues;
use betterlite_config::sections::bedrock_legacy_models::families::{
    Ai21Values, CohereValues as ClassicCohereValues, LlamaValues, MistralValues, TitanValues,
};
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::builtin::Message;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Input {
    Transform(Box<Transform>),
    Constructors(Constructors),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Transform {
    // The class dictionary the classic families start from, as the five config constructors write it.
    #[serde(default)]
    pub(crate) classic: Classic,
    // The AmazonCohereChatConfig constructor calls the case applies before its requests run.
    #[serde(default)]
    pub(crate) cohere_defaults: Vec<ChatValues>,
    pub(crate) requests: Vec<Request>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) model: String,
    pub(crate) messages: Vec<Message>,
    #[serde(default)]
    pub(crate) optional_params: Object,
    #[serde(default)]
    pub(crate) litellm_params: Object,
    #[serde(default)]
    pub(crate) headers: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Classic {
    pub(crate) ai21: Ai21Values,
    pub(crate) cohere: ClassicCohereValues,
    pub(crate) llama: LlamaValues,
    pub(crate) mistral: MistralValues,
    pub(crate) titan: TitanValues,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Constructors {
    #[serde(default)]
    pub(crate) rows: Vec<ConstructorRow>,
    pub(crate) attributes: Vec<AttributeEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConstructorRow {
    #[serde(default)]
    pub(crate) calls: Vec<ChatValues>,
}

// One case-named value in the Python fixture class dictionary, mirrored natively.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttributeEntry {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) value: Option<Json>,
}
