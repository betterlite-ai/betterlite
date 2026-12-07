#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::llm_classifier as section;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::time::sleep;

use crate::capability_classifier::call::{CapabilityCall, CapabilityCompletion};
use crate::capability_classifier::error::CapabilityError;
use crate::capability_classifier::service::{CapabilityRequest, CapabilityService};
use crate::capability_classifier::settings::{Settings, SettingsInputs};
use crate::capability_forecast::config::{Calibration, Config, ResponseFormat};
use crate::classifier_verdict::call::RequestKwargs;
use crate::llm_classifier::call::{ClassifierCallError, ClassifierReply};
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

pub(super) const JUDGE_MODEL: &str = "gpt-4o";
pub(super) const COOLDOWN_SECONDS: f64 = 30.0;

pub(super) enum Reply {
    Verdict {
        content: String,
        cost: Option<&'static str>,
    },
    Timeout,
    Failed,
    Cancelled,
    Slow,
}

pub(super) fn verdict(
    crux: &str,
    rule: &str,
    boundary: &str,
    p_solve: &str,
    cost: Option<&'static str>,
) -> Reply {
    Reply::Verdict {
        content: format!(
            "{{\"crux\":\"{crux}\",\"primary_rule\":\"{rule}\",\"capability_boundary\":\"{boundary}\",\"p_solve\":{p_solve}}}"
        ),
        cost,
    }
}

pub(super) struct ScriptedCompletion {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<CapabilityCall>>,
}

impl ScriptedCompletion {
    pub(super) fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<CapabilityCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn call_count(&self) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub(super) fn last_call(&self) -> CapabilityCall {
        self.calls()
            .last()
            .cloned()
            .expect("the capability classifier was never called")
    }
}

#[async_trait]
impl CapabilityCompletion for ScriptedCompletion {
    async fn complete(
        &self,
        call: &CapabilityCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        let scripted = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        match scripted {
            Some(Reply::Verdict { content, cost }) => Ok(ClassifierReply {
                content,
                cost: cost.map(|text| text.parse::<Decimal>().expect("a decimal cost")),
            }),
            Some(Reply::Timeout) => Err(ClassifierCallError::Timeout),
            Some(Reply::Failed) => Err(ClassifierCallError::Failed {
                message: "the provider failed".to_owned(),
            }),
            Some(Reply::Cancelled) => Err(ClassifierCallError::Cancelled),
            Some(Reply::Slow) => {
                sleep(Duration::from_secs(60)).await;
                Ok(ClassifierReply {
                    content: String::new(),
                    cost: None,
                })
            }
            None => Err(ClassifierCallError::Failed {
                message: "no scripted reply".to_owned(),
            }),
        }
    }
}

pub(super) struct Fixture {
    classifier_present: bool,
    fallback: section::ClassifierFallback,
    system_prompt: Option<String>,
    rubric: Option<section::Rubric>,
    effort: Option<section::ReasoningEffort>,
    timeout_ms: i64,
    cooldown: Option<f64>,
    vision: bool,
    efficient_tier: String,
    capable_tier: String,
    base_threshold: f64,
    threshold_step: f64,
    max_output_tokens: u32,
    calibration: Option<Calibration>,
    response_format: ResponseFormat,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Self {
            classifier_present: true,
            fallback: section::ClassifierFallback::Heuristic,
            system_prompt: None,
            rubric: None,
            effort: None,
            timeout_ms: 3000,
            cooldown: None,
            vision: false,
            efficient_tier: "SIMPLE".to_owned(),
            capable_tier: "COMPLEX".to_owned(),
            base_threshold: 0.5,
            threshold_step: 0.0,
            max_output_tokens: 512,
            calibration: None,
            response_format: ResponseFormat::JsonSchema,
        }
    }

    pub(super) fn without_classifier(mut self) -> Self {
        self.classifier_present = false;
        self
    }

    pub(super) fn with_fallback(mut self, fallback: section::ClassifierFallback) -> Self {
        self.fallback = fallback;
        self
    }

    pub(super) fn with_system_prompt(mut self, prompt: &str) -> Self {
        self.system_prompt = Some(prompt.to_owned());
        self
    }

    pub(super) fn with_rubric(mut self, rubric: section::Rubric) -> Self {
        self.rubric = Some(rubric);
        self
    }

    pub(super) fn with_effort(mut self, effort: section::ReasoningEffort) -> Self {
        self.effort = Some(effort);
        self
    }

    pub(super) fn with_timeout(mut self, timeout_ms: i64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub(super) fn with_breaker(mut self, cooldown: f64) -> Self {
        self.cooldown = Some(cooldown);
        self
    }

    pub(super) fn with_vision(mut self) -> Self {
        self.vision = true;
        self
    }

    pub(super) fn with_tiers(mut self, efficient: &str, capable: &str) -> Self {
        self.efficient_tier = efficient.to_owned();
        self.capable_tier = capable.to_owned();
        self
    }

    pub(super) fn with_step(mut self, step: f64) -> Self {
        self.threshold_step = step;
        self
    }

    pub(super) fn with_calibration(mut self, version: &str, slope: f64, intercept: f64) -> Self {
        self.calibration = Some(Calibration {
            version: version.to_owned(),
            slope,
            intercept,
        });
        self
    }

    pub(super) fn with_mode(mut self, mode: ResponseFormat) -> Self {
        self.response_format = mode;
        self
    }
}

pub(super) fn classifier_config(spec: &Fixture) -> section::Config {
    let vision = section::VisionConfig {
        enabled: spec.vision,
        max_images: 1,
    };
    let llm = section::LlmConfig {
        model: JUDGE_MODEL.to_owned(),
        vision,
        reasoning_effort: spec.effort,
        timeout_ms: spec.timeout_ms,
        circuit_breaker_enabled: spec.cooldown.is_some(),
        cooldown_seconds: spec.cooldown.unwrap_or(COOLDOWN_SECONDS),
        classification_rubric: spec.rubric,
        system_prompt: spec.system_prompt.clone(),
    };
    section::Config {
        classifier_type: section::ClassifierType::Capability,
        classifier_llm_config: spec.classifier_present.then_some(llm),
        classifier_fallback: spec.fallback,
    }
}

pub(super) fn capability_config(spec: &Fixture) -> Config {
    let efficient_tier = spec.efficient_tier.clone();
    let capable_tier = spec.capable_tier.clone();
    let base_threshold = spec.base_threshold;
    let threshold_step = spec.threshold_step;
    let max_output_tokens = spec.max_output_tokens;
    let calibration = spec.calibration.clone();
    let response_format = spec.response_format;
    Config {
        efficient_tier,
        capable_tier,
        base_threshold,
        threshold_step,
        max_output_tokens,
        calibration,
        response_format,
    }
}

pub(super) fn tiers() -> TierSet {
    let mut pools = BTreeMap::new();
    for (tier, model) in [
        ("SIMPLE", "probe-simple"),
        ("MEDIUM", "probe-medium"),
        ("COMPLEX", "probe-complex"),
        ("REASONING", "probe-reasoning"),
    ] {
        pools.insert(
            tier.to_owned(),
            TierPool::Single(TierModelEntry {
                model_name: model.to_owned(),
                params: IndexMap::new(),
            }),
        );
    }
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

pub(super) fn resolve(spec: &Fixture) -> Result<Settings, CapabilityError> {
    let classifier = classifier_config(spec);
    Settings::resolve(&SettingsInputs {
        classifier: &classifier,
        capability: &capability_config(spec),
        model_declares_vision_support: spec.vision,
    })
}

pub(super) fn settings_of(spec: &Fixture) -> Settings {
    resolve(spec).expect("the fixture capability settings resolve")
}

pub(super) fn clock_fn(clock: Arc<AtomicU64>) -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(move || {
        let millis = clock.load(Ordering::SeqCst);
        f64::from(u32::try_from(millis).unwrap_or(u32::MAX)).mul_add(0.001_f64, 0.0_f64)
    })
}

pub(super) fn harness(
    spec: &Fixture,
    replies: Vec<Reply>,
) -> (CapabilityService, Arc<ScriptedCompletion>, Arc<AtomicU64>) {
    let settings = settings_of(spec);
    let completion = Arc::new(ScriptedCompletion::new(replies));
    let clock = Arc::new(AtomicU64::new(0));
    let service = CapabilityService::new(
        settings,
        Arc::<ScriptedCompletion>::clone(&completion),
        clock_fn(Arc::clone(&clock)),
    );
    (service, completion, clock)
}

pub(super) fn request<'request>(
    prompt: &'request str,
    messages: &'request [ChatMessage],
    kwargs: Option<&'request RequestKwargs>,
) -> CapabilityRequest<'request> {
    CapabilityRequest {
        prompt,
        request_kwargs: kwargs,
        messages,
        markers: &[],
        encrypted_task: None,
    }
}

pub(super) fn message(role: Role, text: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Text(text.to_owned())),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

pub(super) fn image_message(url: &str) -> ChatMessage {
    let source = format!("{{\"type\":\"image_url\",\"image_url\":{{\"url\":\"{url}\"}}}}");
    let part: ContentPart = serde_json::from_str(&source).expect("an image part");
    ChatMessage {
        role: Role::User,
        content: Some(MessageContent::Parts(vec![part])),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

pub(super) fn attribution_kwargs() -> RequestKwargs {
    let mut metadata = IndexMap::new();
    metadata.insert(
        "user_api_key".to_owned(),
        Json::Text("sk-caller-key".to_owned()),
    );
    let mut body = IndexMap::new();
    body.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
    body.insert("model".to_owned(), Json::Text(JUDGE_MODEL.to_owned()));
    let mut proxy = IndexMap::new();
    proxy.insert("body".to_owned(), Json::Object(body));
    let mut kwargs = IndexMap::new();
    kwargs.insert("metadata".to_owned(), Json::Object(metadata));
    kwargs.insert("proxy_server_request".to_owned(), Json::Object(proxy));
    kwargs.insert(
        "litellm_session_id".to_owned(),
        Json::Text("session-7".to_owned()),
    );
    kwargs.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    kwargs
}

pub(super) fn object(value: &Json) -> &IndexMap<String, Json> {
    match value {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("expected a JSON object, got {value:?}")
        }
    }
}
