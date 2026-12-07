use betterlite_openai::chat::{MessageContent, Role};
use rstest::rstest;

use crate::classifier_context::images::{
    ClassifierGate, ImagePart, ImagePartKind, ImageUrl, VisionSettings,
};
use crate::classifier_context::payload::DELEGATED_TASK_TEXT;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::fuse_presets::get_fuse_presets;
use crate::tier_definitions::checks::ClassifierKind;
use crate::tier_definitions::model::TierPool;
use crate::two_solver_classifier::config::ResponseFormat;
use crate::two_solver_classifier::decision::classify_reply;
use crate::two_solver_classifier::error::TwoSolverError;
use crate::two_solver_classifier::message::{
    TaskContext, TaskRequest, messages, task_context, user_payload,
};
use crate::two_solver_classifier::prompt::{
    CONFIGURED_PROFILES_HEADER, SCHEMA_COMPACT, SCHEMA_PROMPT, SYSTEM_PROMPT, response_format,
    system_prompt,
};
use crate::two_solver_classifier::validation::validate_router;

use super::{
    base_tiers, calibration, chat, configured, decision, drafting, inputs, model, number, parsed,
    part, parts_message, pool, text, verdict_json,
};

#[derive(Debug, Clone, Copy)]
enum Behavior {
    ResponseFormatSchema,
    ResponseFormatObject,
    SystemPromptSchema,
    SystemPromptObject,
    ProfilesFromText,
    ProfilesFromPresets,
    TextBeatsPreset,
    UnknownPresetEvenWithText,
    UnresolvedProfiles,
    CalibrationGolden,
    CalibrationIdentity,
    CalibrationIndependent,
    FallbackOnMalformedReply,
    FallbackOnSchemaError,
    ProseReplyParses,
    SelectionByGap,
    IntegerProbabilities,
    SignalsCarryNoBodies,
    TaskContextAsks,
    TaskContextEncrypted,
    TaskContextPromptFallback,
    TaskContextImages,
    TaskPayloadAndMessages,
    MessagesWithImages,
    RouterAccepts,
}

#[rstest]
#[case::response_format_schema(Behavior::ResponseFormatSchema)]
#[case::response_format_object(Behavior::ResponseFormatObject)]
#[case::system_prompt_schema(Behavior::SystemPromptSchema)]
#[case::system_prompt_object(Behavior::SystemPromptObject)]
#[case::profiles_from_text(Behavior::ProfilesFromText)]
#[case::profiles_from_presets(Behavior::ProfilesFromPresets)]
#[case::text_beats_preset(Behavior::TextBeatsPreset)]
#[case::unknown_preset_even_with_text(Behavior::UnknownPresetEvenWithText)]
#[case::unresolved_profiles(Behavior::UnresolvedProfiles)]
#[case::calibration_golden(Behavior::CalibrationGolden)]
#[case::calibration_identity(Behavior::CalibrationIdentity)]
#[case::calibration_independent(Behavior::CalibrationIndependent)]
#[case::fallback_on_malformed_reply(Behavior::FallbackOnMalformedReply)]
#[case::fallback_on_schema_error(Behavior::FallbackOnSchemaError)]
#[case::prose_reply_parses(Behavior::ProseReplyParses)]
#[case::selection_by_gap(Behavior::SelectionByGap)]
#[case::integer_probabilities(Behavior::IntegerProbabilities)]
#[case::signals_carry_no_bodies(Behavior::SignalsCarryNoBodies)]
#[case::task_context_asks(Behavior::TaskContextAsks)]
#[case::task_context_encrypted(Behavior::TaskContextEncrypted)]
#[case::task_context_prompt_fallback(Behavior::TaskContextPromptFallback)]
#[case::task_context_images(Behavior::TaskContextImages)]
#[case::task_payload_and_messages(Behavior::TaskPayloadAndMessages)]
#[case::messages_with_images(Behavior::MessagesWithImages)]
#[case::router_accepts(Behavior::RouterAccepts)]
fn two_solver_classifier_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::ResponseFormatSchema => assert_response_format_schema(),
        Behavior::ResponseFormatObject => {
            assert_eq!(
                render_format(ResponseFormat::JsonObject),
                r#"{"type":"json_object"}"#
            );
        }
        Behavior::SystemPromptSchema => assert_system_prompt(false),
        Behavior::SystemPromptObject => assert_system_prompt(true),
        Behavior::ProfilesFromText => assert_profiles_from_text(),
        Behavior::ProfilesFromPresets => assert_profiles_from_presets(),
        Behavior::TextBeatsPreset => assert_text_beats_preset(),
        Behavior::UnknownPresetEvenWithText => assert_unknown_preset_even_with_text(),
        Behavior::UnresolvedProfiles => assert_unresolved_profiles(),
        Behavior::CalibrationGolden => assert_calibration_golden(),
        Behavior::CalibrationIdentity => assert_calibration_identity(),
        Behavior::CalibrationIndependent => assert_calibration_independent(),
        Behavior::FallbackOnMalformedReply => assert_fallback_on_malformed_reply(),
        Behavior::FallbackOnSchemaError => assert_fallback_on_schema_error(),
        Behavior::ProseReplyParses => assert_prose_reply_parses(),
        Behavior::SelectionByGap => assert_selection_by_gap(),
        Behavior::IntegerProbabilities => assert_integer_probabilities(),
        Behavior::SignalsCarryNoBodies => assert_signals_carry_no_bodies(),
        Behavior::TaskContextAsks => assert_task_context_asks(),
        Behavior::TaskContextEncrypted => assert_task_context_encrypted(),
        Behavior::TaskContextPromptFallback => assert_task_context_prompt_fallback(),
        Behavior::TaskContextImages => assert_task_context_images(),
        Behavior::TaskPayloadAndMessages => assert_task_payload_and_messages(),
        Behavior::MessagesWithImages => assert_messages_with_images(),
        Behavior::RouterAccepts => assert_router_accepts(),
    }
}

fn render_format(mode: ResponseFormat) -> String {
    serde_json::to_string(&response_format(mode).unwrap()).unwrap()
}

fn assert_response_format_schema() {
    let rendered = render_format(ResponseFormat::JsonSchema);
    let expected = format!(
        r#"{{"type":"json_schema","json_schema":{{"schema":{SCHEMA_COMPACT},"name":"LLMV2Verdict","strict":true}}}}"#
    );
    assert_eq!(rendered, expected);
    assert!(SCHEMA_COMPACT.starts_with(r#"{"$defs":{"LLMV2Demands""#));
    assert!(SCHEMA_COMPACT.ends_with(r#""title":"LLMV2Verdict","type":"object"}"#));
}

fn assert_system_prompt(object_mode: bool) {
    let mut drafted = drafting();
    if object_mode {
        drafted.response_format = ResponseFormat::JsonObject;
    }
    let config = drafted.validate().unwrap();
    let prompt = system_prompt(&config, "efficient-model", "capable-model").unwrap();
    assert!(prompt.starts_with("You forecast whole-task success for a model router.\n"));
    assert!(prompt.contains("Do not optimize cost or output a selected model.\n"));
    let mut expected = SYSTEM_PROMPT.to_owned();
    expected.push_str(CONFIGURED_PROFILES_HEADER);
    expected.push_str(r#"{"prompt_version": "llm-v2-1", "harness": "harness profile", "efficient": {"model": "efficient-model", "profile": "efficient profile"}, "capable": {"model": "capable-model", "profile": "capable profile"}}"#);
    if object_mode {
        let schema = format!("\n\nResponse JSON schema:\n{SCHEMA_PROMPT}");
        let mut with_schema = expected.clone();
        with_schema.push_str(&schema);
        assert_eq!(prompt, with_schema);
        assert!(prompt.contains(r#""$defs": {"LLMV2Demands": {"additionalProperties": false"#));
        assert!(prompt.ends_with(r#""title": "LLMV2Verdict", "type": "object"}"#));
    } else {
        assert_eq!(prompt, expected);
        assert!(!prompt.contains("Response JSON schema"));
    }
}

fn assert_profiles_from_text() {
    let texts = configured().profile_texts().unwrap();
    assert_eq!(texts.efficient.as_ref(), super::EFFICIENT_PROFILE);
    assert_eq!(texts.capable.as_ref(), super::CAPABLE_PROFILE);
    assert_eq!(texts.harness.as_ref(), super::HARNESS_PROFILE);
}

fn assert_profiles_from_presets() {
    let catalog = get_fuse_presets().unwrap();
    let model_preset = catalog.models.first().unwrap();
    let harness_preset = catalog.harnesses.first().unwrap();
    let mut drafted = drafting();
    drafted.efficient_profile = None;
    drafted.capable_profile = None;
    drafted.harness = None;
    drafted.efficient_profile_preset = Some(model_preset.id.clone());
    drafted.capable_profile_preset = Some(model_preset.id.clone());
    drafted.harness_preset = Some(harness_preset.id.clone());
    let texts = drafted.validate().unwrap().profile_texts().unwrap();
    assert_eq!(texts.efficient, model_preset.text);
    assert_eq!(texts.capable, model_preset.text);
    assert_eq!(texts.harness, harness_preset.text);
}

fn assert_text_beats_preset() {
    let catalog = get_fuse_presets().unwrap();
    let preset = catalog.models.first().unwrap();
    let mut drafted = drafting();
    drafted.efficient_profile = Some(text("explicit text"));
    drafted.efficient_profile_preset = Some(preset.id.clone());
    let texts = drafted.validate().unwrap().profile_texts().unwrap();
    assert_eq!(texts.efficient.as_ref(), "explicit text");
}

fn assert_unknown_preset_even_with_text() {
    let mut drafted = drafting();
    drafted.efficient_profile = Some(text("explicit text"));
    drafted.efficient_profile_preset = Some("no-such-preset".to_owned());
    assert!(matches!(
        drafted.validate().unwrap_err(),
        TwoSolverError::EfficientProfileUnresolved
    ));
    let catalog = get_fuse_presets().unwrap();
    let harness_preset = catalog.harnesses.first().unwrap();
    let mut kind_mismatch = drafting();
    kind_mismatch.efficient_profile = None;
    kind_mismatch.efficient_profile_preset = Some(harness_preset.id.clone());
    assert!(matches!(
        kind_mismatch.validate().unwrap_err(),
        TwoSolverError::EfficientProfileUnresolved
    ));
}

fn assert_unresolved_profiles() {
    let mut efficient = drafting();
    efficient.efficient_profile = None;
    assert!(matches!(
        efficient.validate().unwrap_err(),
        TwoSolverError::EfficientProfileUnresolved
    ));
    let mut capable = drafting();
    capable.capable_profile = None;
    assert!(matches!(
        capable.validate().unwrap_err(),
        TwoSolverError::CapableProfileUnresolved
    ));
    let mut harness = drafting();
    harness.harness = None;
    assert!(matches!(
        harness.validate().unwrap_err(),
        TwoSolverError::HarnessUnresolved
    ));
    let mut harness_model = drafting();
    harness_model.harness = None;
    harness_model.harness_preset = Some("no-such-harness".to_owned());
    assert!(matches!(
        harness_model.validate().unwrap_err(),
        TwoSolverError::HarnessUnresolved
    ));
}

fn assert_calibration_golden() {
    let mut drafted = drafting();
    drafted.calibration = Some(calibration(
        "v1",
        (1.5_f64, number("-0.2")),
        (0.5_f64, 0.3_f64),
    ));
    let decision = decision(&drafted.validate().unwrap(), "0.6", "0.5");
    assert_eq!(
        decision.efficient.to_bits(),
        number("0.6006556334096468").to_bits()
    );
    assert_eq!(
        decision.capable.to_bits(),
        number("0.574442516811659").to_bits()
    );
    assert!(decision.use_efficient());
    assert_eq!(
        decision.signals(),
        vec![
            "llm-v2:prompt=llm-v2-1",
            "llm-v2:reasoning=multistep",
            "llm-v2:scope=coupled",
            "llm-v2:specification=ambiguous",
            "llm-v2:verification=partial",
            "llm-v2:raw-efficient=0.600000",
            "llm-v2:raw-capable=0.500000",
            "llm-v2:efficient=0.600656",
            "llm-v2:capable=0.574443",
            "llm-v2:max-quality-gap=0.100000",
            "llm-v2:calibration=v1",
        ]
    );
}

fn assert_calibration_identity() {
    let mut drafted = drafting();
    drafted.calibration = Some(calibration("v1", (1.0_f64, 0.0_f64), (2.0_f64, 1.0_f64)));
    let config = drafted.validate().unwrap();
    let floor = decision(&config, "0", "0");
    assert_eq!(
        floor.efficient.to_bits(),
        number("1.0000000000000008e-06").to_bits()
    );
    assert_eq!(
        floor.capable.to_bits(),
        number("2.7182872650234717e-12").to_bits()
    );
    let ceiling = decision(&config, "1", "0.5");
    assert_eq!(ceiling.efficient.to_bits(), number("0.999999").to_bits());
    assert_eq!(
        ceiling.capable.to_bits(),
        number("0.7310585786300049").to_bits()
    );
    let middle = decision(&config, "0.25", "0.25");
    assert_eq!(middle.efficient.to_bits(), number("0.25").to_bits());
    assert_eq!(
        middle.capable.to_bits(),
        number("0.23196931668407392").to_bits()
    );
    let low = decision(&config, "0.1", "0.1");
    assert_eq!(
        low.capable.to_bits(),
        number("0.03246939341192976").to_bits()
    );
}

fn assert_calibration_independent() {
    let mut drafted = drafting();
    drafted.calibration = Some(calibration("v1", (2.0_f64, 1.0_f64), (1.0_f64, 0.0_f64)));
    let config = drafted.validate().unwrap();
    let decision = decision(&config, "0.5", "0.25");
    assert_eq!(
        decision.efficient.to_bits(),
        number("0.7310585786300049").to_bits()
    );
    assert_eq!(decision.capable.to_bits(), number("0.25").to_bits());
}

fn assert_fallback_on_malformed_reply() {
    let outcome = classify_reply(&configured(), b"the model refused");
    assert_eq!(outcome.tier, "REASONING");
    assert_eq!(outcome.signals, vec!["llm-v2:fallback-capable"]);
    assert_eq!(outcome.cause, RoutingDecisionCause::LlmV2Fallback);
    assert!(outcome.decision.is_none());
}

fn assert_fallback_on_schema_error() {
    let blank = verdict_json("0.5", "0.5").replace("the crux", "   ");
    let outcome = classify_reply(&configured(), blank.as_bytes());
    assert_eq!(outcome.tier, "REASONING");
    assert_eq!(outcome.cause, RoutingDecisionCause::LlmV2Fallback);
    let extra = verdict_json("0.5", "0.5").replace("the crux", "the crux\",\"extra\":1");
    let outcome = classify_reply(&configured(), extra.as_bytes());
    assert!(outcome.decision.is_none());
}

fn assert_prose_reply_parses() {
    let reply = format!(
        "Sure, here is the verdict:\n```json\n{}\n```\nThat is all.",
        verdict_json("0.5", "0.5")
    );
    let outcome = classify_reply(&configured(), reply.as_bytes());
    assert_eq!(outcome.cause, RoutingDecisionCause::LlmV2Classifier);
    assert!(outcome.decision.is_some());
}

fn assert_selection_by_gap() {
    let config = configured();
    let within = classify_reply(&config, verdict_json("0.9", "0.95").as_bytes());
    assert_eq!(within.tier, "SIMPLE");
    let equal = classify_reply(&config, verdict_json("0.9", "0.9").as_bytes());
    assert_eq!(equal.tier, "SIMPLE");
    let beyond = classify_reply(&config, verdict_json("0.5", "0.9").as_bytes());
    assert_eq!(beyond.tier, "REASONING");
    let reversed = classify_reply(&config, verdict_json("0.9", "0.5").as_bytes());
    assert_eq!(reversed.tier, "SIMPLE");
}

fn assert_integer_probabilities() {
    let decision = decision(&configured(), "1", "0");
    assert_eq!(decision.efficient.to_bits(), 1.0_f64.to_bits());
    assert_eq!(decision.capable.to_bits(), 0.0_f64.to_bits());
    assert!(decision.use_efficient());
}

fn assert_signals_carry_no_bodies() {
    let reply = verdict_json("0.5", "0.5").replace("the crux", "SECRET-CRUX");
    let outcome = classify_reply(&configured(), reply.as_bytes());
    assert!(
        outcome
            .signals
            .iter()
            .all(|signal| !signal.contains("SECRET"))
    );
    assert!(
        outcome
            .signals
            .iter()
            .any(|signal| signal == "llm-v2:calibration=none")
    );
}

fn assert_task_context_asks() {
    let messages = [
        chat(Role::User, "first ask"),
        chat(Role::Assistant, "an answer"),
        chat(Role::User, "second ask"),
    ];
    let request = TaskRequest {
        prompt: "the prompt",
        system_prompt: Some("caller system"),
        request_kwargs: None,
        messages: &messages,
        markers: &[],
        encrypted_task: false,
        gate: ClassifierGate::CallsLlm,
        vision: None,
    };
    let context = task_context(&request).unwrap();
    assert_eq!(context.caller_constraints.as_deref(), Some("caller system"));
    assert_eq!(context.task_and_follow_ups, vec!["first ask", "second ask"]);
    assert!(context.images.is_empty());
}

fn assert_task_context_encrypted() {
    let messages = [chat(Role::User, "the delegated task")];
    let request = TaskRequest {
        prompt: "the prompt",
        system_prompt: None,
        request_kwargs: None,
        messages: &messages,
        markers: &[],
        encrypted_task: true,
        gate: ClassifierGate::CallsLlm,
        vision: None,
    };
    let context = task_context(&request).unwrap();
    assert_eq!(context.task_and_follow_ups, vec![DELEGATED_TASK_TEXT]);
    assert_eq!(context.caller_constraints, None);
}

fn assert_task_context_prompt_fallback() {
    let request = TaskRequest {
        prompt: "the prompt",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: false,
        gate: ClassifierGate::CallsLlm,
        vision: None,
    };
    assert_eq!(
        task_context(&request).unwrap().task_and_follow_ups,
        vec!["the prompt"]
    );
    let only_system = [chat(Role::System, "nothing to do")];
    let request = TaskRequest {
        prompt: "the prompt",
        system_prompt: None,
        request_kwargs: None,
        messages: &only_system,
        markers: &[],
        encrypted_task: false,
        gate: ClassifierGate::CallsLlm,
        vision: None,
    };
    assert_eq!(
        task_context(&request).unwrap().task_and_follow_ups,
        vec!["the prompt"]
    );
}

fn assert_task_context_images() {
    let messages = [
        parts_message(
            Role::User,
            vec![part(
                r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,OLD"}}"#,
            )],
        ),
        parts_message(
            Role::User,
            vec![
                part(r#"{"type":"text","text":"draw it"}"#),
                part(r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,NEW"}}"#),
            ],
        ),
    ];
    let vision = VisionSettings {
        enabled: true,
        max_images: 1,
        model_declares_vision_support: true,
    };
    let request = TaskRequest {
        prompt: "unused",
        system_prompt: None,
        request_kwargs: None,
        messages: &messages,
        markers: &[],
        encrypted_task: false,
        gate: ClassifierGate::CallsLlm,
        vision: Some(&vision),
    };
    let context = task_context(&request).unwrap();
    assert_eq!(context.images.len(), 1);
    assert_eq!(
        context.images.first().unwrap().image_url.url,
        "data:image/png;base64,NEW"
    );
    assert_eq!(context.task_and_follow_ups, vec!["draw it"]);
    let remote = [parts_message(
        Role::User,
        vec![part(
            r#"{"type":"image_url","image_url":{"url":"https://example.test/x.png"}}"#,
        )],
    )];
    let request = TaskRequest {
        prompt: "unused",
        system_prompt: None,
        request_kwargs: None,
        messages: &remote,
        markers: &[],
        encrypted_task: false,
        gate: ClassifierGate::CallsLlm,
        vision: Some(&vision),
    };
    assert!(task_context(&request).unwrap().images.is_empty());
    let request = TaskRequest {
        prompt: "unused",
        system_prompt: None,
        request_kwargs: None,
        messages: &messages,
        markers: &[],
        encrypted_task: false,
        gate: ClassifierGate::DoesNotCallLlm,
        vision: Some(&vision),
    };
    assert!(task_context(&request).unwrap().images.is_empty());
}

fn assert_task_payload_and_messages() {
    let context = TaskContext {
        caller_constraints: Some("sys".to_owned()),
        task_and_follow_ups: vec!["a".to_owned(), "b".to_owned()],
        images: Vec::new(),
    };
    assert_eq!(
        user_payload(&context),
        r#"{"caller_constraints": "sys", "task_and_follow_ups": ["a", "b"]}"#
    );
    let without_caller = TaskContext {
        caller_constraints: None,
        task_and_follow_ups: vec!["a".to_owned()],
        images: Vec::new(),
    };
    assert_eq!(
        user_payload(&without_caller),
        r#"{"caller_constraints": null, "task_and_follow_ups": ["a"]}"#
    );
    let built = messages("system text", &context).unwrap();
    assert_eq!(built.len(), 2);
    assert_eq!(built[0].role, Role::System);
    assert_eq!(
        built[0].content,
        Some(MessageContent::Text("system text".to_owned()))
    );
    assert_eq!(built[1].role, Role::User);
    assert_eq!(
        built[1].content,
        Some(MessageContent::Text(user_payload(&context)))
    );
}

fn assert_messages_with_images() {
    let context = TaskContext {
        caller_constraints: None,
        task_and_follow_ups: vec!["draw it".to_owned()],
        images: vec![ImagePart {
            kind: ImagePartKind::ImageUrl,
            image_url: ImageUrl {
                url: "data:image/png;base64,AAAA".to_owned(),
            },
        }],
    };
    let built = messages("system text", &context).unwrap();
    let Some(MessageContent::Parts(parts)) = built[1].content.as_ref() else {
        panic!("an image task always carries parts");
    };
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].kind, "text");
    assert_eq!(
        parts[0].fields.get("text").and_then(|value| value.as_str()),
        Some(user_payload(&context).as_str())
    );
    assert_eq!(parts[1].kind, "image_url");
    assert_eq!(
        parts[1]
            .fields
            .get("image_url")
            .and_then(|value| value.get("url"))
            .and_then(|url| url.as_str()),
        Some("data:image/png;base64,AAAA")
    );
}

fn assert_router_accepts() {
    let config = configured();
    let tiers = base_tiers();
    validate_router(Some(&config), &inputs(&tiers)).unwrap();
    let mut with_empty_pool = base_tiers();
    with_empty_pool.pools.insert("MEDIUM".to_owned(), pool(&[]));
    validate_router(Some(&config), &inputs(&with_empty_pool)).unwrap();
    let mut single = base_tiers();
    single.pools.insert(
        "SIMPLE".to_owned(),
        TierPool::Single(model("efficient-model")),
    );
    validate_router(Some(&config), &inputs(&single)).unwrap();
    let mut heuristic = inputs(&tiers);
    heuristic.classifier_type = ClassifierKind::Heuristic;
    validate_router(None, &heuristic).unwrap();
}
