mod plugins;

use std::fmt::Display;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::routing_plugins::DEFAULT_CLASSIFIER_TIMEOUT_MS;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::complexity_scoring::classify::Scorer;
use betterlite_router::complexity_scoring::config as scoring_config;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::llm_classifier::error::ClassifierError;
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::routing_plugins::classify::PluginClassifier;
use betterlite_router::routing_plugins::error::RoutingPluginError;
use betterlite_router::routing_plugins::pipeline::{
    CANDIDATES_KEY, SIGNALS_KEY, filter_by_candidates, run_routing_plugins,
};
use betterlite_router::routing_plugins::tier_pick::{TierRequest, pick_with_plugins};
use betterlite_router::routing_plugins::{PluginMessages, RoutingPlugin};
use betterlite_router::tier_definitions::checks::ClassifierFallback;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use self::plugins::{Classifier, Keep, Seen, deployment, tier_set};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Router,
    Classify,
    Tier,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Input {
    pub stage: Stage,
    pub models: Vec<String>,
    pub plugins: Vec<KeepSpec>,
    pub tiers: IndexMap<String, Vec<String>>,
    pub classifier: ClassifierSpec,
    pub default_model_fallback: bool,
    pub default_model: Option<String>,
    pub timeout_ms: Option<u64>,
    pub messages: Vec<JsonObject>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeepSpec {
    pub keep: Option<Vec<String>>,
    pub signal: String,
    pub pad: usize,
    pub echo: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClassifierSpec {
    pub label: Option<String>,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Answer,
    Hang,
    Fail,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Fields {
    seen: Vec<Vec<String>>,
    signals: Option<JsonObject>,
    candidates: Option<Vec<String>>,
    kept: Option<Vec<String>>,
    tier: Option<String>,
    tier_signals: Vec<String>,
    cause: Option<RoutingDecisionCause>,
    model: Option<String>,
    error: Option<String>,
}

fn invalid(error: &dyn Display) -> OperationError {
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}

pub(crate) fn run(
    input: &Input,
    random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| invalid(&error))?;
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let plugins: Vec<Arc<dyn RoutingPlugin>> = input
        .plugins
        .iter()
        .map(|spec| -> Arc<dyn RoutingPlugin> {
            Arc::new(Keep {
                spec: spec.clone(),
                seen: Arc::clone(&seen),
            })
        })
        .collect();
    let mut output = runtime.block_on(drive(input, &plugins, &seen, random))?;
    output.seen = take(&mut *seen.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(ProbeOutput::RoutingPlugins(Output(Box::new(output))))
}

async fn drive(
    input: &Input,
    plugins: &[Arc<dyn RoutingPlugin>],
    seen: &Seen,
    random: &mut InjectedRandom<'_>,
) -> Result<Fields, OperationError> {
    let messages = PluginMessages {
        raw_messages: input.messages.clone(),
        structured_messages: input.messages.clone(),
    };
    if input.stage == Stage::Router {
        return Ok(router_stage(input, plugins, messages).await);
    }
    let tiers = tier_set(&input.tiers);
    let scoring = scoring_config::Config::resolve(&scoring_section::Config::default())
        .map_err(|error| invalid(&error))?;
    let scorer = Scorer::new(scoring).map_err(|error| invalid(&error))?;
    let plugin = Classifier {
        spec: input.classifier.clone(),
        seen: Arc::clone(seen),
    };
    let classifier_fallback = if input.default_model_fallback {
        ClassifierFallback::DefaultModel
    } else {
        ClassifierFallback::Heuristic
    };
    let millis = input.timeout_ms.unwrap_or(DEFAULT_CLASSIFIER_TIMEOUT_MS);
    let classifier = PluginClassifier {
        plugin: Some(&plugin),
        tiers: &tiers,
        classifier_fallback,
        scorer: &scorer,
        timeout: Duration::from_millis(millis),
        default_model: input.default_model.as_deref(),
    };
    complexity_stage(input.stage, &classifier, plugins, messages, random).await
}

async fn complexity_stage(
    stage: Stage,
    classifier: &PluginClassifier<'_>,
    plugins: &[Arc<dyn RoutingPlugin>],
    messages: PluginMessages,
    random: &mut InjectedRandom<'_>,
) -> Result<Fields, OperationError> {
    let mut output = Fields::default();
    let outcome = classifier
        .classify(&REQUEST, messages.clone(), JsonObject::new())
        .await;
    let classification = match outcome {
        Ok(classification) => classification,
        Err(ClassifierError::Cancelled) => {
            output.error = Some("cancelled".to_owned());
            return Ok(output);
        }
        Err(error) => return Err(invalid(&error)),
    };
    if stage == Stage::Classify {
        output.tier = Some(classification.tier.name().to_owned());
        output.tier_signals = classification.signals;
        output.cause = Some(classification.cause);
        return Ok(output);
    }
    let request = TierRequest {
        tiers: classifier.tiers,
        tier_key: classification.tier.name(),
        allowed_models: None,
        messages,
        metadata: JsonObject::new(),
    };
    match pick_with_plugins(plugins, request, random).await {
        Ok(model) => output.model = Some(model),
        Err(error) => output.error = Some(error_kind(&error).to_owned()),
    }
    if random.exhausted {
        return Err(OperationError::SamplesExhausted {
            message: "the tier pick drew past the samples".to_owned(),
        });
    }
    Ok(output)
}

// the prompt never reaches a plugin; only the heuristic fallback scores it
const REQUEST: ClassifierRequest<'static> = ClassifierRequest {
    prompt: "hello",
    system_prompt: None,
    request_kwargs: None,
    messages: &[],
    markers: &[],
    encrypted_task: None,
};

async fn router_stage(
    input: &Input,
    plugins: &[Arc<dyn RoutingPlugin>],
    messages: PluginMessages,
) -> Fields {
    let mut output = Fields::default();
    let mut metadata = JsonObject::new();
    if let Err(error) =
        run_routing_plugins(plugins, input.models.clone(), messages, &mut metadata).await
    {
        output.error = Some(error_kind(&error).to_owned());
        return output;
    }
    if let Some(Json::Object(signals)) = metadata.get(SIGNALS_KEY) {
        output.signals = Some(signals.clone());
    }
    if let Some(Json::List(names)) = metadata.get(CANDIDATES_KEY) {
        output.candidates = Some(names.iter().filter_map(text).collect());
    }
    let deployments: Vec<_> = input.models.iter().map(|name| deployment(name)).collect();
    let kept = match &output.candidates {
        Some(candidates) => filter_by_candidates(deployments, candidates),
        None => deployments,
    };
    let models: Vec<String> = kept
        .iter()
        .filter_map(|spec| spec.litellm_params.get("model").and_then(text))
        .collect();
    if models.is_empty() {
        output.error = Some("no_deployments".to_owned());
    } else {
        output.kept = Some(models);
    }
    output
}

fn text(value: &Json) -> Option<String> {
    match value {
        Json::Text(name) => Some(name.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

const fn error_kind(error: &RoutingPluginError) -> &'static str {
    match error {
        RoutingPluginError::Plugin { .. } => "plugin_failed",
        RoutingPluginError::ReplyTooLarge { .. } => "reply_too_large",
        RoutingPluginError::Reply { .. } => "reply_invalid",
        RoutingPluginError::NoModelsForTier { .. } => "no_models",
        RoutingPluginError::NoCandidatesLeft { .. } => "no_candidates",
        RoutingPluginError::Pick(_) => "pick_failed",
    }
}
