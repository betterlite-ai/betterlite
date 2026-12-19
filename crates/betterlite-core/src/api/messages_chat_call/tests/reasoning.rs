use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_prompts::arguments::json::Json as PromptJson;
use indexmap::IndexMap;
use serde_json::from_str;

use crate::api::messages_chat_call::arguments::prepare_completion_arguments;
use crate::api::messages_chat_call::records::{
    ArgumentsInput, MessagesChatPolicies, ReasoningPolicies,
};
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_reasoning_route::AutoSummary;
use crate::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ModelMetadata, ProviderLookup, ProviderResolution,
    ResolvedTarget,
};
use crate::responses_bridge::ModelInfoError;

use super::{Declared, Echo, Unsupported, arguments, json_value, object};

// The openai deployments the routed call can land on advertise reasoning, and the rewritten one keeps minimal
const ROUTED_INFO: &str =
    r#"{"supports_reasoning":true,"supports_minimal_reasoning_effort":"yes"}"#;
const CHAT_INFO: &str = r#"{"supports_reasoning":true}"#;

struct Reasoning {
    cost: ModelCostMap,
}

impl Reasoning {
    fn new() -> Self {
        Self {
            cost: ModelCostMap::parse(b"{}").expect("the empty model map parses"),
        }
    }
}

impl ProviderResolution for Reasoning {
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        Some(ResolvedTarget {
            model: lookup.model.unwrap_or_default().to_owned(),
            provider: String::from("openai"),
            api_base: None,
        })
    }
}

impl ModelMetadata for Reasoning {
    fn model_info(
        &self,
        model: Option<&str>,
        _custom_llm_provider: Option<&str>,
    ) -> Option<ModelInfo> {
        let source = match model {
            Some("gpt-4o-mini" | "gpt-4o-chat") => CHAT_INFO,
            Some("openai/responses/gpt-4o-mini" | "openai/responses/gpt-4o-chat") => ROUTED_INFO,
            Some(_) | None => return None,
        };
        let fields = from_str(source).ok()?;
        Some(ModelInfo { fields })
    }

    fn model_cost(&self) -> &ModelCostMap {
        &self.cost
    }
}

impl BridgePolicy for Reasoning {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Ok(BridgeOutcome {
            mode: Some(String::from("chat")),
            model: request.model.to_owned(),
        })
    }
}

fn reasoning_policies<'policies>(
    settings: AdapterSettings<'policies>,
    seams: &'policies Reasoning,
) -> MessagesChatPolicies<'policies> {
    MessagesChatPolicies {
        settings,
        summary: AutoSummary {
            global: false,
            environment: None,
        },
        reasoning: ReasoningPolicies {
            provider: seams,
            metadata: seams,
            bridge: seams,
        },
    }
}

#[tokio::test]
async fn routed_thinking_normalizes_the_effort_first() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let seams = Reasoning::new();
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let thinking = json_value(r#"{"type":"enabled"}"#);
    let translated = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hi"}],"reasoning_effort":"minimal"}"#,
    );
    let mut declared_arguments = arguments(&messages);
    declared_arguments.thinking = Some(&thinking);
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: declared_arguments,
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &Echo::scripted(translated),
        &reasoning_policies(settings, &seams),
        &mut predicates,
    )
    .await
    .expect("the routed arguments prepare");
    assert_eq!(
        prepared.kwargs.get("model"),
        Some(&PromptJson::Text(String::from(
            "openai/responses/gpt-4o-mini"
        ))),
        "the openai thinking request moves to the responses deployment"
    );
    assert_eq!(
        prepared.kwargs.get("reasoning_effort"),
        Some(&PromptJson::Object(object(r#"{"effort":"low"}"#))),
        "the effort is normalized before the route reads the model that rewrites it"
    );
}

#[tokio::test]
async fn chat_target_keeps_the_normalized_plain_effort() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let seams = Reasoning::new();
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let thinking = json_value(r#"{"type":"enabled","summary":"detailed"}"#);
    let translated = object(
        r#"{"model":"gpt-4o-chat","messages":[{"role":"user","content":"Hi"}],"reasoning_effort":{"summary":"detailed","effort":"minimal"}}"#,
    );
    let mut declared_arguments = arguments(&messages);
    declared_arguments.thinking = Some(&thinking);
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: declared_arguments,
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &Echo::scripted(translated),
        &reasoning_policies(settings, &seams),
        &mut predicates,
    )
    .await
    .expect("the chat arguments prepare");
    assert_eq!(
        prepared.kwargs.get("model"),
        Some(&PromptJson::Text(String::from(
            "openai/responses/gpt-4o-chat"
        ))),
        "the routed model keeps the deployment the route chose"
    );
    assert_eq!(
        prepared.kwargs.get("reasoning_effort"),
        Some(&PromptJson::Text(String::from("low"))),
        "a chat target keeps the effort the bridge policy accepted, normalized first"
    );
}
