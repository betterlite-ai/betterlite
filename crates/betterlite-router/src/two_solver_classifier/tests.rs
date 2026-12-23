#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::future::pending;
use std::io;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::llm_classifier as section;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::time::{Instant, advance, timeout};
use tracing::subscriber::{DefaultGuard, set_default};

use crate::classifier_context::native::{NativePayload, ReasoningOverride};
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_message_text::markers::DEFAULT_REMINDER_MARKERS;
use crate::complexity_scoring::config::TierBoundaries;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::fuse_presets::ProfileText;
use crate::llm_classifier::call::{ClassifierCallError, ClassifierReply};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::ClassifierRequest;
use crate::llm_classifier::settings::SettingsInputs;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use super::call::{SolverCall, SolverCompletion};
use super::config::{Calibration, Config, ProbabilityCalibration, PromptVersion, ResponseFormat};
use super::decision::{Decision, classify};
use super::error::TwoSolverError;
use super::outcome::SolverOutcome;
use super::prompt::system_prompt;
use super::reply::{MAX_SOLVER_REPLY_BYTES, parse_solver_reply};
use super::service::TwoSolverService;
use super::settings::{SettingsError, SolverSettings};
use super::validation::RouterInputs;
use super::verdict::Verdict;

mod behaviors;
mod boundaries;

const EFFICIENT_PROFILE: &str = "efficient profile";
const CAPABLE_PROFILE: &str = "capable profile";
const HARNESS_PROFILE: &str = "harness profile";

fn text(value: &str) -> ProfileText {
    ProfileText::try_from(value.to_owned()).unwrap()
}

fn drafting() -> Config {
    Config {
        efficient_tier: "SIMPLE".to_owned(),
        capable_tier: "REASONING".to_owned(),
        efficient_profile: Some(text(EFFICIENT_PROFILE)),
        capable_profile: Some(text(CAPABLE_PROFILE)),
        harness: Some(text(HARNESS_PROFILE)),
        efficient_profile_preset: None,
        capable_profile_preset: None,
        harness_preset: None,
        max_quality_gap: 0.1_f64,
        max_output_tokens: 1024,
        response_format: ResponseFormat::JsonSchema,
        calibration: None,
    }
}

fn configured() -> Config {
    drafting().validate().unwrap()
}

fn calibration(version: &str, efficient: (f64, f64), capable: (f64, f64)) -> Calibration {
    Calibration {
        version: version.to_owned(),
        prompt_version: PromptVersion::LlmV2One,
        efficient: ProbabilityCalibration {
            slope: efficient.0,
            intercept: efficient.1,
        },
        capable: ProbabilityCalibration {
            slope: capable.0,
            intercept: capable.1,
        },
    }
}

fn verdict_json(efficient: &str, capable: &str) -> String {
    format!(
        r#"{{"crux":"the crux","demands":{{"reasoning":"multistep","scope":"coupled","specification":"ambiguous"}},"verification":"partial","forecasts":{{"efficient":{{"likely_failure":"efficient fails","p_solve":{efficient}}},"capable":{{"likely_failure":"capable fails","p_solve":{capable}}}}}}}"#
    )
}

fn parsed(input: &str) -> Verdict {
    parse_solver_reply(input.as_bytes()).unwrap()
}

fn decision(config: &Config, efficient: &str, capable: &str) -> Decision {
    classify(config, parsed(&verdict_json(efficient, capable)))
}

fn number(text: &str) -> f64 {
    text.parse().unwrap()
}

fn chat(role: Role, text: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Text(text.to_owned())),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn part(json: &str) -> ContentPart {
    serde_json::from_str(json).unwrap()
}

fn parts_message(role: Role, parts: Vec<ContentPart>) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Parts(parts)),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn model(name: &str) -> TierModelEntry {
    TierModelEntry {
        model_name: name.to_owned(),
        params: IndexMap::new(),
    }
}

fn pool(names: &[&str]) -> TierPool {
    TierPool::Pool(names.iter().map(|name| model(name)).collect())
}

fn tier_set(simple: &[&str], capable: &[&str], extra: Option<(&str, &[&str])>) -> TierSet {
    let mut pools = IndexMap::new();
    pools.insert("SIMPLE".to_owned(), pool(simple));
    pools.insert("REASONING".to_owned(), pool(capable));
    if let Some((name, models)) = extra {
        pools.insert(name.to_owned(), pool(models));
    }
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

fn base_tiers() -> TierSet {
    tier_set(&["efficient-model"], &["capable-model"], None)
}

fn inputs(tiers: &TierSet) -> RouterInputs<'_> {
    RouterInputs {
        classifier_type: ClassifierKind::LlmV2,
        classifier_fallback: ClassifierFallback::Heuristic,
        adaptive: false,
        classification_prompt: None,
        classification_examples: None,
        classifier_prompt_override: false,
        tiers,
    }
}

#[rstest]
fn replays_the_solver_json_corpus(#[files("fuzz/corpus/solver_json/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    if name.contains("invalid") {
        let _error = parse_solver_reply(&bytes).unwrap_err();
    } else {
        parse_solver_reply(&bytes).unwrap();
    }
}

type Answer = Result<ClassifierReply, ClassifierCallError>;

struct Recorder {
    calls: Mutex<Vec<SolverCall>>,
    answers: Mutex<VecDeque<Answer>>,
}

#[async_trait]
impl SolverCompletion for Recorder {
    async fn complete(&self, call: &SolverCall) -> Answer {
        self.calls.lock().unwrap().push(call.clone());
        let next = self.answers.lock().unwrap().pop_front();
        match next {
            Some(answer) => answer,
            None => pending().await,
        }
    }
}

fn classifier_config() -> section::Config {
    section::Config {
        classifier_type: section::ClassifierType::LlmV2,
        classifier_fallback: section::ClassifierFallback::Heuristic,
        classifier_llm_config: Some(section::LlmConfig {
            model: "judge".to_owned(),
            vision: section::VisionConfig {
                enabled: true,
                max_images: 1,
            },
            reasoning_effort: Some(section::ReasoningEffort::High),
            timeout_ms: 500,
            circuit_breaker_enabled: true,
            cooldown_seconds: 10.0_f64,
            classification_rubric: None,
            system_prompt: None,
        }),
    }
}

fn solver_settings(config: &Config) -> SolverSettings {
    solver_settings_with_global_logging(config, false)
}

fn solver_settings_with_global_logging(
    config: &Config,
    turn_off_message_logging: bool,
) -> SolverSettings {
    let tiers = tier_set(&["fast", "other"], &["strong", "last"], None);
    let classifier = classifier_config();
    SolverSettings::resolve(
        &solver_inputs(&classifier, &tiers),
        config,
        turn_off_message_logging,
    )
    .unwrap()
}

fn solver_inputs<'input>(
    classifier: &'input section::Config,
    tiers: &'input TierSet,
) -> SettingsInputs<'input> {
    SettingsInputs {
        classifier,
        tiers,
        boundaries: TierBoundaries {
            simple_medium: 0.1_f64,
            medium_complex: 0.2_f64,
            complex_reasoning: 0.3_f64,
        },
        heuristic_first_max_tier: None,
        hybrid_boundary_margin: None,
        classification_prompt: None,
        classification_examples: None,
        context: ContextSettings::default(),
        model_declares_vision_support: true,
    }
}

fn solver(settings: SolverSettings, answers: Vec<Answer>) -> (TwoSolverService, Arc<Recorder>) {
    let recorder = Arc::new(Recorder {
        calls: Mutex::default(),
        answers: Mutex::new(VecDeque::from(answers)),
    });
    let start = Instant::now();
    let service = TwoSolverService::new(
        settings,
        Arc::<Recorder>::clone(&recorder),
        Arc::new(move || start.elapsed().as_secs_f64()),
    );
    (service, recorder)
}

fn ask() -> ClassifierRequest<'static> {
    ClassifierRequest {
        prompt: "task",
        system_prompt: Some("short"),
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    }
}

fn answer(content: String) -> ClassifierReply {
    ClassifierReply {
        content,
        cost: Some(Decimal::ONE),
    }
}

fn fields(value: &Json) -> &IndexMap<String, Json> {
    let Json::Object(map) = value else {
        panic!("expected object")
    };
    map
}

#[tokio::test(start_paused = true)]
async fn solver_call_chat() {
    let config = configured();
    let (service, recorder) = solver(
        solver_settings(&config),
        vec![Ok(answer(verdict_json("0.6", "0.69")))],
    );
    let messages = [chat(Role::User, "first"), chat(Role::User, "last")];
    let kwargs = serde_json::from_str(
        r#"{"litellm_session_id":"sid","turn_off_message_logging":true,
        "proxy_server_request":{"body":{"api_key":"hidden","model":"parent"}}}"#,
    )
    .unwrap();
    let request = ClassifierRequest {
        messages: &messages,
        request_kwargs: Some(&kwargs),
        ..ask()
    };
    let result = service.classify(&request).await.unwrap();
    assert_eq!(result.tier.name(), "SIMPLE");
    assert_eq!(result.signals, decision(&config, "0.6", "0.69").signals());
    assert_eq!(result.signals.len(), 11);
    assert_eq!(result.cause, RoutingDecisionCause::LlmV2Classifier);
    assert_eq!(result.classifier_cost, Some(Decimal::ONE));
    let forecast = result.forecast.unwrap();
    assert_eq!(
        format!(
            "{:.2}/{:.2}",
            forecast.efficient_p_solve, forecast.capable_p_solve
        ),
        "0.60/0.69"
    );
    let call = recorder.calls.lock().unwrap().pop().unwrap();
    assert_chat_request(&call, &config);
}

fn assert_chat_request(call: &SolverCall, config: &Config) {
    assert_eq!(call.model, "judge");
    assert_eq!(call.timeout, Duration::from_millis(500));
    assert_eq!(call.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(call.max_output_tokens, 1024);
    assert_eq!(call.native, None);
    assert_eq!(call.turn_off_message_logging, Some(true));
    assert_eq!(
        call.session.get("litellm_session_id"),
        Some(&Json::Text("sid".to_owned()))
    );
    assert_eq!(
        call.metadata.get("internal_call_origin"),
        Some(&Json::Text("autorouter_classifier".to_owned()))
    );
    assert_eq!(
        call.messages.first(),
        Some(&chat(
            Role::System,
            &system_prompt(config, "fast", "strong").unwrap()
        ))
    );
    assert_eq!(
        call.messages.last(),
        Some(&chat(
            Role::User,
            r#"{"caller_constraints": "short", "task_and_follow_ups": ["first", "last"]}"#
        ))
    );
    assert_eq!(
        fields(&call.response_format).get("type"),
        Some(&Json::Text("json_schema".to_owned()))
    );
    assert_proxy(call);
}

fn assert_proxy(call: &SolverCall) {
    let proxy = fields(&call.proxy_server_request);
    let masked = fields(proxy.get("originating_request_masked").unwrap());
    assert_eq!(masked.get("model"), Some(&Json::Text("parent".to_owned())));
    assert_eq!(
        masked.get("api_key"),
        Some(&Json::Text("REDACTED".to_owned()))
    );
    let body = fields(proxy.get("body").unwrap());
    assert_eq!(body.get("response_format"), Some(&call.response_format));
    assert_eq!(
        body.get("reasoning_effort"),
        Some(&Json::Text("high".to_owned()))
    );
    assert_eq!(
        body.get("max_tokens"),
        Some(&Json::Number(Number::from(1024_u32)))
    );
    assert!(!body.contains_key("max_output_tokens"));
}

#[tokio::test(start_paused = true)]
async fn solver_call_native() {
    let mut config = configured();
    config.max_output_tokens = 77;
    let (service, recorder) = solver(
        solver_settings(&config),
        vec![Ok(answer(verdict_json("0.1", "0.9")))],
    );
    let encrypted = serde_json::from_str(r#"{"type":"agent_message","id":"item"}"#).unwrap();
    let request = ClassifierRequest {
        encrypted_task: Some(&encrypted),
        ..ask()
    };
    let result = service.classify(&request).await.unwrap();
    assert_eq!(result.tier.name(), "REASONING");
    assert!(result.forecast.is_some());
    let call = recorder.calls.lock().unwrap().pop().unwrap();
    assert_eq!(call.max_output_tokens, 77);
    assert_eq!(call.reasoning_effort.as_deref(), Some("high"));
    let native = call.native.unwrap();
    assert_eq!(native.input.last(), Some(&encrypted));
    assert!(
        serde_json::to_string(&native.input)
            .unwrap()
            .contains("The delegated task")
    );
    let body = fields(fields(&call.proxy_server_request).get("body").unwrap());
    assert_native_reasoning(&native, body);
    assert_eq!(
        body.get("max_output_tokens"),
        Some(&Json::Number(Number::from(77_u32)))
    );
    assert!(!body.contains_key("max_tokens"));
    assert_eq!(body.get("input"), Some(&Json::List(native.input)));
}

fn assert_native_reasoning(native: &NativePayload, body: &IndexMap<String, Json>) {
    assert_eq!(
        native.reasoning,
        Some(ReasoningOverride {
            effort: "high".to_owned()
        })
    );
    let reasoning = fields(body.get("reasoning").unwrap());
    assert_eq!(
        reasoning.get("effort"),
        Some(&Json::Text("high".to_owned()))
    );
}

#[tokio::test(start_paused = true)]
async fn solver_call_object_and_images() {
    let mut config = configured();
    config.response_format = ResponseFormat::JsonObject;
    let (service, recorder) = solver(solver_settings(&config), vec![Ok(answer(String::new()))]);
    let messages = [parts_message(
        Role::User,
        vec![part(
            r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}"#,
        )],
    )];
    let request = ClassifierRequest {
        messages: &messages,
        ..ask()
    };
    let result = service.classify(&request).await.unwrap();
    assert_eq!(result.classifier_cost, Some(Decimal::ONE));
    let call = recorder.calls.lock().unwrap().pop().unwrap();
    assert_eq!(
        serde_json::to_string(&call.response_format).unwrap(),
        r#"{"type":"json_object"}"#
    );
    let system = serde_json::to_string(call.messages.first().unwrap()).unwrap();
    assert!(system.contains("Response JSON schema:"));
    let user = serde_json::to_string(call.messages.last().unwrap()).unwrap();
    assert!(user.find("task_and_follow_ups").unwrap() < user.find("image_url").unwrap());
}

#[tokio::test(start_paused = true)]
async fn solver_call_request_context() {
    let (service, recorder) = solver(
        solver_settings(&configured()),
        vec![Ok(answer(verdict_json("0.6", "0.65")))],
    );
    let messages = [chat(
        Role::User,
        "<system-reminder>skills catalog</system-reminder>\nship the patch",
    )];
    let kwargs = serde_json::from_str(r#"{"metadata":{"user_agent":"claude-cli/1.0.0"}}"#).unwrap();
    let request = ClassifierRequest {
        system_prompt: Some("harness instructions"),
        request_kwargs: Some(&kwargs),
        messages: &messages,
        markers: DEFAULT_REMINDER_MARKERS,
        ..ask()
    };
    let result = service.classify(&request).await.unwrap();
    assert_eq!(result.tier.name(), "SIMPLE");
    let call = recorder.calls.lock().unwrap().pop().unwrap();
    assert_eq!(
        call.messages.last(),
        Some(&chat(
            Role::User,
            r#"{"caller_constraints": null, "task_and_follow_ups": ["ship the patch"]}"#
        ))
    );
}

#[tokio::test(start_paused = true)]
async fn solver_call_vision_gates() {
    let config = configured();
    let messages = image_messages();
    let disabled_vision = section::VisionConfig {
        enabled: false,
        max_images: 2,
    };
    let hidden = recorded_call(
        settings_with_vision(&config, disabled_vision, true),
        &messages,
    )
    .await;
    assert_no_image_parts(&hidden);
    let enabled_vision = section::VisionConfig {
        enabled: true,
        max_images: 2,
    };
    let unsupported = recorded_call(
        settings_with_vision(&config, enabled_vision, false),
        &messages,
    )
    .await;
    assert_no_image_parts(&unsupported);
    let capped = recorded_call(
        settings_with_vision(&config, enabled_vision, true),
        &messages,
    )
    .await;
    assert_image_parts(&capped);
}

fn settings_with_vision(
    config: &Config,
    vision: section::VisionConfig,
    model_declares_vision_support: bool,
) -> SolverSettings {
    let mut classifier = classifier_config();
    classifier.classifier_llm_config.as_mut().unwrap().vision = vision;
    let tiers = tier_set(&["fast", "other"], &["strong", "last"], None);
    let mut inputs = solver_inputs(&classifier, &tiers);
    inputs.model_declares_vision_support = model_declares_vision_support;
    SolverSettings::resolve(&inputs, config, false).unwrap()
}

fn image_messages() -> [ChatMessage; 1] {
    [parts_message(
        Role::User,
        vec![
            part(r#"{"type":"text","text":"inspect"}"#),
            part(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,ONE"}}"#),
            part(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,TWO"}}"#),
            part(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,THREE"}}"#),
        ],
    )]
}

async fn recorded_call(settings: SolverSettings, messages: &[ChatMessage]) -> SolverCall {
    let (service, recorder) = solver(settings, vec![Ok(answer(verdict_json("0.1", "0.9")))]);
    let request = ClassifierRequest { messages, ..ask() };
    service.classify(&request).await.unwrap();
    recorder.calls.lock().unwrap().pop().unwrap()
}

fn assert_no_image_parts(call: &SolverCall) {
    let user = call.messages.last().unwrap();
    let Some(MessageContent::Text(task)) = &user.content else {
        panic!("expected a text-only user message");
    };
    assert_eq!(
        task.as_str(),
        r#"{"caller_constraints": "short", "task_and_follow_ups": ["inspect"]}"#
    );
}

fn assert_image_parts(call: &SolverCall) {
    let user = call.messages.last().unwrap();
    let Some(MessageContent::Parts(parts)) = &user.content else {
        panic!("expected a parts user message");
    };
    let expected_text = part(
        r#"{"type":"text","text":"{\"caller_constraints\": \"short\", \"task_and_follow_ups\": [\"inspect\"]}"}"#,
    );
    let expected = vec![
        part(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,ONE"}}"#),
        part(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,TWO"}}"#),
    ];
    assert_eq!(parts[0], expected_text);
    assert_eq!(&parts[1..], expected.as_slice());
}

#[tokio::test(start_paused = true)]
async fn solver_call_failure_sequence() {
    let failed = ClassifierCallError::Failed {
        message: "provider".to_owned(),
    };
    let (service, recorder) = solver(
        solver_settings(&configured()),
        vec![
            Ok(answer("{}".to_owned())),
            Err(failed),
            Err(ClassifierCallError::Cancelled),
            Err(ClassifierCallError::Timeout),
            Ok(answer(String::new())),
            Ok(answer(verdict_json("0.5", "0.5"))),
        ],
    );
    let invalid = service.classify(&ask()).await.unwrap();
    assert_invalid(&invalid);
    let provider = service.classify(&ask()).await.unwrap();
    assert_eq!(
        provider,
        SolverOutcome {
            classifier_cost: None,
            ..invalid.clone()
        }
    );
    assert!(matches!(
        service.classify(&ask()).await,
        Err(ClassifierError::Cancelled)
    ));
    assert_recovery(&service, &invalid, &provider).await;
    assert_eq!(recorder.calls.lock().unwrap().len(), 7);
}

fn assert_invalid(invalid: &SolverOutcome) {
    assert_eq!(invalid.tier.name(), "REASONING");
    assert_eq!(invalid.signals, ["llm-v2:fallback-capable"]);
    assert_eq!(invalid.cause, RoutingDecisionCause::LlmV2Fallback);
    assert_eq!(invalid.forecast, None);
    assert_eq!(invalid.classifier_cost, Some(Decimal::ONE));
}

async fn assert_recovery(
    service: &TwoSolverService,
    invalid: &SolverOutcome,
    provider: &SolverOutcome,
) {
    assert_eq!(service.classify(&ask()).await.unwrap(), *provider);
    let denied = assert_circuit_denied(service).await;
    assert_recovery_cycle(service, invalid, provider, &denied).await;
}

async fn assert_circuit_denied(service: &TwoSolverService) -> SolverOutcome {
    let denied = service.classify(&ask()).await.unwrap();
    assert_eq!(
        denied.signals,
        ["llm-v2:fallback-capable", "classifier-circuit-open"]
    );
    assert_eq!(denied.classifier_cost, None);
    denied
}

async fn assert_recovery_cycle(
    service: &TwoSolverService,
    invalid: &SolverOutcome,
    provider: &SolverOutcome,
    denied: &SolverOutcome,
) {
    advance(Duration::from_secs(10)).await;
    assert_eq!(service.classify(&ask()).await.unwrap(), *invalid);
    assert_eq!(service.classify(&ask()).await.unwrap(), *denied);
    advance(Duration::from_secs(10)).await;
    assert!(service.classify(&ask()).await.unwrap().forecast.is_some());
    assert_eq!(service.classify(&ask()).await.unwrap(), *provider);
    assert_eq!(service.classify(&ask()).await.unwrap(), *denied);
}

#[tokio::test(start_paused = true)]
async fn solver_call_timeouts() {
    let mut settings = solver_settings(&configured());
    settings.timeout = Duration::ZERO;
    let (zero, unused) = solver(settings, vec![]);
    let fallback = zero.classify(&ask()).await.unwrap();
    assert_eq!(fallback.classifier_cost, None);
    assert_eq!(zero.classify(&ask()).await.unwrap().signals.len(), 2);
    assert!(unused.calls.lock().unwrap().is_empty());
    let (service, recorder) = solver(solver_settings(&configured()), vec![]);
    let started = Instant::now();
    assert_eq!(service.classify(&ask()).await.unwrap(), fallback);
    assert_eq!(started.elapsed(), Duration::from_millis(500));
    advance(Duration::from_secs(10)).await;
    let retried = Instant::now();
    assert_eq!(service.classify(&ask()).await.unwrap(), fallback);
    assert_eq!(retried.elapsed(), Duration::from_millis(500));
    assert_eq!(service.classify(&ask()).await.unwrap().signals.len(), 2);
    assert_eq!(recorder.calls.lock().unwrap().len(), 2);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(self) -> String {
        let bytes = mem::take(&mut *self.0.lock().unwrap());
        String::from_utf8(bytes).unwrap()
    }
}

fn capture_logs() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (captured, set_default(subscriber))
}

#[tokio::test(start_paused = true)]
async fn solver_call_private_rejection() {
    let content = verdict_json("2.0", "0.5").replace("the crux", "PRIVATE_MARKER");
    let public_settings = solver_settings(&configured());
    assert_rejection_warning(public_settings, &ask(), content.clone(), true).await;
    let global_private = solver_settings_with_global_logging(&configured(), true);
    assert_rejection_warning(global_private, &ask(), content.clone(), false).await;
    let kwargs = serde_json::from_str(r#"{"turn_off_message_logging":true}"#).unwrap();
    let request = ClassifierRequest {
        request_kwargs: Some(&kwargs),
        ..ask()
    };
    let request_private = solver_settings(&configured());
    assert_rejection_warning(request_private, &request, content, false).await;
}

async fn assert_rejection_warning(
    settings: SolverSettings,
    request: &ClassifierRequest<'_>,
    content: String,
    raw_visible: bool,
) {
    let (logs, guard) = capture_logs();
    let (service, _recorder) = solver(settings, vec![Ok(answer(content))]);
    let outcome = service.classify(request).await.unwrap();
    drop(guard);
    assert_eq!(outcome.tier.name(), "REASONING");
    assert_eq!(outcome.cause, RoutingDecisionCause::LlmV2Fallback);
    assert_eq!(outcome.classifier_cost, Some(Decimal::ONE));
    let logged = logs.text();
    assert!(logged.contains("ComplexityRouter: classifier verdict rejected"));
    assert_eq!(logged.contains("PRIVATE_MARKER"), raw_visible);
}

#[tokio::test(start_paused = true)]
async fn solver_call_oversized_reply() {
    let oversized = format!("OVERSIZED_SECRET{}", "x".repeat(MAX_SOLVER_REPLY_BYTES));
    let bytes = oversized.len();
    let (logs, guard) = capture_logs();
    let (service, _recorder) = solver(solver_settings(&configured()), vec![Ok(answer(oversized))]);
    let outcome = service.classify(&ask()).await.unwrap();
    drop(guard);
    assert_eq!(outcome.tier.name(), "REASONING");
    assert_eq!(outcome.signals, ["llm-v2:fallback-capable"]);
    assert_eq!(outcome.cause, RoutingDecisionCause::LlmV2Fallback);
    assert_eq!(outcome.classifier_cost, Some(Decimal::ONE));
    let logged = logs.text();
    assert!(logged.contains("ComplexityRouter: classifier verdict rejected"));
    assert!(logged.contains(&format!(
        "the classifier reply is {bytes} bytes, over the {MAX_SOLVER_REPLY_BYTES}-byte parsing limit"
    )));
    assert!(logged.contains("raw reply withheld"));
    assert!(!logged.contains("message logging is off"));
    assert!(!logged.contains("OVERSIZED_SECRET"));
}

#[test]
fn solver_call_requires_settings() {
    let mut classifier = classifier_config();
    classifier.classifier_llm_config = None;
    let tiers = base_tiers();
    let result = SolverSettings::resolve(&solver_inputs(&classifier, &tiers), &configured(), false);
    assert!(matches!(
        result,
        Err(SettingsError::MissingClassifierConfig)
    ));
    let empty = tier_set(&[], &["strong"], None);
    let missing = SolverSettings::resolve(
        &solver_inputs(&classifier_config(), &empty),
        &configured(),
        false,
    );
    assert!(
        matches!(missing, Err(SettingsError::Solver(TwoSolverError::TierModelGroup { tier })) if tier == "SIMPLE")
    );
    let mut invalid = configured();
    invalid.capable_tier = "unknown".to_owned();
    let unknown = SolverSettings::resolve(
        &solver_inputs(&classifier_config(), &tiers),
        &invalid,
        false,
    );
    assert!(matches!(
        unknown,
        Err(SettingsError::Solver(TwoSolverError::UnknownTier {
            field: "capable_tier",
            ..
        }))
    ));
}

#[tokio::test(start_paused = true)]
async fn solver_call_breaker_disabled() {
    let mut classifier = classifier_config();
    classifier
        .classifier_llm_config
        .as_mut()
        .unwrap()
        .circuit_breaker_enabled = false;
    let settings = SolverSettings::resolve(
        &solver_inputs(&classifier, &base_tiers()),
        &configured(),
        false,
    )
    .unwrap();
    assert_eq!(settings.circuit_cooldown_seconds, None);
    let (service, recorder) = solver(
        settings,
        vec![
            Err(ClassifierCallError::Timeout),
            Ok(answer(verdict_json("0.6", "0.7"))),
        ],
    );
    let first = service.classify(&ask()).await.unwrap();
    assert_eq!(first.signals, ["llm-v2:fallback-capable"]);
    let second = service.classify(&ask()).await.unwrap();
    assert_eq!(second.tier.name(), "SIMPLE");
    assert_eq!(recorder.calls.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn solver_call_cancelled_probe() {
    let (service, recorder) = solver(
        solver_settings(&configured()),
        vec![
            Err(ClassifierCallError::Timeout),
            Err(ClassifierCallError::Cancelled),
        ],
    );
    let initial = service.classify(&ask()).await.unwrap();
    assert_eq!(initial.signals.len(), 1);
    advance(Duration::from_secs(10)).await;
    assert!(matches!(
        service.classify(&ask()).await,
        Err(ClassifierError::Cancelled)
    ));
    let after = service.classify(&ask()).await.unwrap();
    assert_eq!(
        after.signals,
        ["llm-v2:fallback-capable", "classifier-circuit-open"]
    );
    advance(Duration::from_secs(10)).await;
    let request = ask();
    let cancelled = timeout(Duration::from_millis(1), service.classify(&request)).await;
    let _elapsed = cancelled.unwrap_err();
    assert_eq!(service.classify(&request).await.unwrap(), after);
    advance(Duration::from_secs(10)).await;
    assert_eq!(service.classify(&request).await.unwrap(), initial);
    assert_eq!(recorder.calls.lock().unwrap().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn solver_call_invalid_metadata() {
    let (service, recorder) = solver(
        solver_settings(&configured()),
        vec![Ok(answer(verdict_json("0.6", "0.7")))],
    );
    let kwargs =
        serde_json::from_str(r#"{"turn_off_message_logging":"os.environ/PRIVATE"}"#).unwrap();
    let request = ClassifierRequest {
        request_kwargs: Some(&kwargs),
        ..ask()
    };
    let failed = service.classify(&request).await.unwrap();
    assert_eq!(failed.signals, ["llm-v2:fallback-capable"]);
    assert_eq!(failed.classifier_cost, None);
    assert!(recorder.calls.lock().unwrap().is_empty());
    assert!(service.classify(&ask()).await.unwrap().forecast.is_some());
}

#[tokio::test(start_paused = true)]
async fn solver_call_calibration() {
    let mut config = drafting();
    config.calibration = Some(calibration(
        "adjusted",
        (1.0_f64, 2.0_f64),
        (1.0_f64, -2.0_f64),
    ));
    let checked = config.validate().unwrap();
    let (service, _recorder) = solver(
        solver_settings(&checked),
        vec![Ok(answer(verdict_json("0.4", "0.6")))],
    );
    let result = service.classify(&ask()).await.unwrap();
    let forecast = result.forecast.unwrap();
    assert_eq!(result.tier.name(), "SIMPLE");
    assert_eq!(forecast.calibration_version.as_deref(), Some("adjusted"));
    assert!(forecast.efficient > forecast.capable);
    assert!(forecast.efficient_p_solve < forecast.capable_p_solve);
    assert_eq!(format!("{:.1}", forecast.max_quality_gap), "0.1");
}

#[tokio::test(start_paused = true)]
async fn solver_call_configured_tiers() {
    let mut config = drafting();
    config.efficient_tier = "MEDIUM".to_owned();
    config.capable_tier = "COMPLEX".to_owned();
    let checked = config.validate().unwrap();
    let tiers = TierSet {
        definitions: None,
        pools: IndexMap::from([
            ("MEDIUM".to_owned(), pool(&["medium-model"])),
            ("COMPLEX".to_owned(), pool(&["complex-model"])),
        ]),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    };
    let classifier = classifier_config();
    let settings =
        SolverSettings::resolve(&solver_inputs(&classifier, &tiers), &checked, false).unwrap();
    let (service, _recorder) = solver(
        settings,
        vec![
            Ok(answer(verdict_json("0.8", "0.85"))),
            Ok(answer(verdict_json("0.1", "0.9"))),
            Ok(answer("{}".to_owned())),
        ],
    );
    let efficient = service.classify(&ask()).await.unwrap();
    assert_eq!(efficient.tier.name(), "MEDIUM");
    assert_eq!(efficient.cause, RoutingDecisionCause::LlmV2Classifier);
    let capable = service.classify(&ask()).await.unwrap();
    assert_eq!(capable.tier.name(), "COMPLEX");
    assert_eq!(capable.cause, RoutingDecisionCause::LlmV2Classifier);
    let malformed = service.classify(&ask()).await.unwrap();
    assert_eq!(malformed.tier.name(), "COMPLEX");
    assert_eq!(malformed.cause, RoutingDecisionCause::LlmV2Fallback);
    assert_eq!(malformed.classifier_cost, Some(Decimal::ONE));
}
