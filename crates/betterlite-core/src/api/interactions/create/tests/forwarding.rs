use std::sync::Arc;
use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::Params;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::types::config::GenerationConfig;
use betterlite_interactions::types::content::{Content, TextContent};
use betterlite_interactions::types::interaction::{InteractionInput, Turn, TurnContent};
use betterlite_interactions::types::json::{Json as InteractionJson, Object as InteractionObject};
use betterlite_interactions::types::tools::Tool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use crate::api::interactions::create::error::InteractionCreateError;
use crate::api::interactions::create::request::{
    InteractionCreateInput, InteractionEnvironment, InteractionInputItem, InteractionStep,
    InteractionStepContent, InteractionStepKind,
};
use crate::api::interactions::create::tests::fakes::Operation;
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureRequest, INTERACTION_BODY, Lookup, ResolutionFixture, SyncHarness,
    TransformSeen, fetch_error, long_poll_settings, text,
};
use crate::api::interactions::create::{CreateAnswer, acreate, create};

fn rich_step_input() -> InteractionCreateInput {
    InteractionCreateInput::List(vec![
        InteractionInputItem::Step(InteractionStep {
            kind: InteractionStepKind::UserInput,
            content: Some(InteractionStepContent::Text(String::from("hi"))),
        }),
        InteractionInputItem::Step(InteractionStep {
            kind: InteractionStepKind::ModelOutput,
            content: Some(InteractionStepContent::Content(Content::Text(
                TextContent {
                    text: Some(String::from("answer")),
                    annotations: None,
                },
            ))),
        }),
    ])
}

fn rich_generation_config() -> GenerationConfig {
    GenerationConfig {
        temperature: Some(0.25_f64),
        top_p: Some(0.75_f64),
        seed: None,
        stop_sequences: Some(vec![String::from("STOP")]),
        tool_choice: None,
        thinking_level: None,
        thinking_summaries: None,
        max_output_tokens: Some(128_i64),
        speech_config: None,
    }
}

fn rich_native_request() -> FixtureRequest {
    let mut request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .agent("agent-42")
        .input(rich_step_input())
        .tools(vec![Tool::GoogleSearch])
        .generation_config(rich_generation_config())
        .environment(InteractionEnvironment::Name(String::from("env_1")))
        .response_modalities(vec![String::from("TEXT")])
        .kwarg(
            "agent_config",
            Json::Object(IndexMap::from([(
                String::from("type"),
                Json::Text(String::from("dynamic")),
            )])),
        )
        .kwarg("litellm_call_id", text("call-rich"));
    request.system_instruction = Some(String::from("be precise"));
    request.stream = Some(false);
    request.store = Some(true);
    request.background = Some(true);
    request.response_mime_type = Some(String::from("application/json"));
    request.previous_interaction_id = Some(String::from("prev_1"));
    request
        .extra_headers
        .insert(String::from("x-extra"), String::from("extra"));
    request.extra_body = Some(Params::from([
        (
            String::from("overridden"),
            JsonValue::Text(String::from("body")),
        ),
        (
            String::from("added"),
            JsonValue::Text(String::from("nested")),
        ),
    ]));
    request.timeout = Some(Duration::from_secs(3));
    request
}

fn dynamic_agent_config() -> JsonValue {
    JsonValue::Object(IndexMap::from([(
        String::from("type"),
        JsonValue::Text(String::from("dynamic")),
    )]))
}

fn google_search_tools() -> JsonValue {
    JsonValue::Array(vec![JsonValue::Object(IndexMap::from([(
        String::from("type"),
        JsonValue::Text(String::from("google_search")),
    )]))])
}

fn assert_param_texts(params: &Params, expected: &[(&str, &str)]) {
    for (name, value) in expected {
        assert_eq!(
            params.get(*name),
            Some(&JsonValue::Text(String::from(*value))),
            "field {name}"
        );
    }
}

fn assert_map_texts(fields: &IndexMap<String, JsonValue>, expected: &[(&str, &str)]) {
    for (name, value) in expected {
        assert_eq!(
            fields.get(*name),
            Some(&JsonValue::Text(String::from(*value))),
            "field {name}"
        );
    }
}

fn assert_rich_input(seen: &TransformSeen) {
    assert_eq!(
        seen.input,
        Some(InteractionInput::TurnList(vec![
            Turn {
                role: Some(String::from("user")),
                content: Some(TurnContent::Text(String::from("hi"))),
            },
            Turn {
                role: Some(String::from("assistant")),
                content: Some(TurnContent::Content(vec![Content::Text(TextContent {
                    text: Some(String::from("answer")),
                    annotations: None,
                })])),
            },
        ]))
    );
}

fn assert_rich_environment(config: &Config, api_base: &str) {
    let environments = config.environments();
    let [seen] = environments.as_slice() else {
        panic!("the native config validates one environment");
    };
    assert_eq!(seen.model, "gemini-2.5-flash");
    assert_eq!(
        seen.headers.get("x-extra").map(String::as_str),
        Some("extra")
    );
    let params = seen
        .litellm_params
        .as_ref()
        .expect("the environment sees litellm params");
    assert_param_texts(
        params,
        &[
            ("api_base", api_base),
            ("api_key", "fixture-key"),
            ("litellm_call_id", "call-rich"),
        ],
    );
    assert_eq!(params.get("agent_config"), Some(&dynamic_agent_config()));
}

fn assert_rich_generation_config(optional: &Params) {
    let Some(JsonValue::Object(config)) = optional.get("generation_config") else {
        panic!("the generation config reaches the provider");
    };
    assert_eq!(
        config.get("temperature"),
        Some(&JsonValue::Number(
            serde_json::Number::from_f64(0.25_f64).expect("a finite temperature")
        ))
    );
    assert_eq!(
        config.get("top_p"),
        Some(&JsonValue::Number(
            serde_json::Number::from_f64(0.75_f64).expect("a finite top_p")
        ))
    );
    assert_eq!(
        config.get("max_output_tokens"),
        Some(&JsonValue::Number(serde_json::Number::from(128_i64)))
    );
    assert_eq!(
        config.get("stop_sequences"),
        Some(&JsonValue::Array(vec![JsonValue::Text(String::from(
            "STOP"
        ))]))
    );
    assert!(!config.contains_key("seed"));
}

fn assert_rich_optional_fields(optional: &Params) {
    assert_param_texts(
        optional,
        &[
            ("system_instruction", "be precise"),
            ("environment", "env_1"),
            ("response_mime_type", "application/json"),
            ("previous_interaction_id", "prev_1"),
        ],
    );
    assert_eq!(optional.get("stream"), Some(&JsonValue::Bool(false)));
    assert_eq!(optional.get("store"), Some(&JsonValue::Bool(true)));
    assert_eq!(optional.get("background"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        optional.get("response_modalities"),
        Some(&JsonValue::Array(vec![JsonValue::Text(String::from(
            "TEXT"
        ))]))
    );
    assert_eq!(optional.get("tools"), Some(&google_search_tools()));
    assert_eq!(optional.get("agent_config"), Some(&dynamic_agent_config()));
}

fn assert_rich_optional_params(optional: &Params) {
    assert_rich_optional_fields(optional);
    assert_rich_generation_config(optional);
}

fn assert_rich_transform(config: &Config, api_base: &str) {
    let transforms = config.transforms();
    let [seen] = transforms.as_slice() else {
        panic!("the native config transforms one request");
    };
    assert_eq!(seen.model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(seen.agent.as_deref(), Some("agent-42"));
    assert_eq!(
        seen.headers.get("x-extra").map(String::as_str),
        Some("extra")
    );
    assert_eq!(
        seen.headers.get("x-fixture").map(String::as_str),
        Some("config")
    );
    assert_param_texts(
        &seen.litellm_params,
        &[
            ("api_base", api_base),
            ("api_key", "fixture-key"),
            ("litellm_call_id", "call-rich"),
        ],
    );
    assert_rich_input(seen);
    assert_rich_optional_params(&seen.optional_params);
}

fn assert_posted_input(fields: &IndexMap<String, JsonValue>) {
    let Some(JsonValue::Array(turns)) = fields.get("input") else {
        panic!("the posted body carries the converted turns");
    };
    assert_eq!(turns.len(), 2_usize);
    let JsonValue::Object(first) = &turns[0] else {
        panic!("the first turn is an object");
    };
    assert_map_texts(first, &[("role", "user"), ("content", "hi")]);
    let JsonValue::Object(second) = &turns[1] else {
        panic!("the second turn is an object");
    };
    assert_map_texts(second, &[("role", "assistant")]);
    let Some(JsonValue::Array(content)) = second.get("content") else {
        panic!("the assistant turn carries content items");
    };
    let JsonValue::Object(item) = &content[0] else {
        panic!("the assistant content item is an object");
    };
    assert_map_texts(item, &[("type", "text"), ("text", "answer")]);
}

fn assert_posted_optional(fields: &IndexMap<String, JsonValue>) {
    let Some(JsonValue::Object(optional)) = fields.get("optional_params") else {
        panic!("the posted body carries optional params");
    };
    assert_map_texts(
        optional,
        &[
            ("system_instruction", "be precise"),
            ("environment", "env_1"),
        ],
    );
    assert_eq!(optional.get("tools"), Some(&google_search_tools()));
    assert_eq!(optional.get("agent_config"), Some(&dynamic_agent_config()));
    let Some(JsonValue::Object(config)) = optional.get("generation_config") else {
        panic!("the posted body carries the generation config");
    };
    assert_eq!(
        config.get("max_output_tokens"),
        Some(&JsonValue::Number(serde_json::Number::from(128_i64)))
    );
}

fn assert_rich_body(body: &str) {
    let parsed: JsonValue = serde_json::from_str(body).expect("the posted body is JSON");
    let JsonValue::Object(fields) = parsed else {
        panic!("the posted body is an object");
    };
    assert_map_texts(
        &fields,
        &[
            ("model", "gemini-2.5-flash"),
            ("agent", "agent-42"),
            ("call_id", "call-rich"),
            ("from_transform", "yes"),
            ("overridden", "body"),
            ("added", "nested"),
        ],
    );
    assert_posted_input(&fields);
    assert_posted_optional(&fields);
}

#[test]
fn native_create_forwards_rich_request_to_provider() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let serving =
        serve(reply("200 OK", &[], INTERACTION_BODY), Duration::ZERO).expect("the fixture serves");
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let request = rich_native_request();

    let answer = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("rich context"),
        &request.request(),
    )
    .expect("the native provider returns a response");

    let CreateAnswer::Complete(response) = answer else {
        panic!("the native provider returns a complete interaction");
    };
    assert_eq!(response.id.as_deref(), Some("interaction_1"));
    assert_eq!(response.status.as_deref(), Some("completed"));
    assert_eq!(response.model.as_deref(), Some("gemini-2.5-flash"));
    let recorded = serving.finish().expect("the fixture exits");
    assert_eq!(recorded.line, "POST /v1beta/interactions HTTP/1.1");
    let head = recorded.head.to_ascii_lowercase();
    assert!(head.contains("x-extra: extra"));
    assert!(head.contains("x-fixture: config"));
    assert_rich_environment(&config, &api_base);
    assert_rich_transform(&config, &api_base);
    assert_rich_body(&recorded.body);
    assert_eq!(config.calls().len(), 1_usize);
}

fn typed_environment() -> InteractionEnvironment {
    InteractionEnvironment::Config(InteractionObject::from([
        (
            String::from("type"),
            InteractionJson::Text(String::from("desktop")),
        ),
        (
            String::from("key"),
            InteractionJson::Text(String::from("env-key")),
        ),
    ]))
}

fn typed_response_format() -> InteractionObject {
    InteractionObject::from([(
        String::from("type"),
        InteractionJson::Text(String::from("json_schema")),
    )])
}

#[test]
fn typed_wire_fields_reach_optional_params() {
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .environment(typed_environment())
        .response_modalities(vec![String::from("TEXT"), String::from("IMAGE")])
        .response_format(typed_response_format());

    let optional = prepared_optional(&request);

    assert_eq!(
        optional.get("environment"),
        Some(&JsonValue::Object(IndexMap::from([
            (
                String::from("type"),
                JsonValue::Text(String::from("desktop"))
            ),
            (
                String::from("key"),
                JsonValue::Text(String::from("env-key"))
            ),
        ])))
    );
    assert_eq!(
        optional.get("response_modalities"),
        Some(&JsonValue::Array(vec![
            JsonValue::Text(String::from("TEXT")),
            JsonValue::Text(String::from("IMAGE")),
        ]))
    );
    assert_eq!(
        optional.get("response_format"),
        Some(&JsonValue::Object(IndexMap::from([(
            String::from("type"),
            JsonValue::Text(String::from("json_schema"))
        )])))
    );
}

fn prepared_optional(request: &FixtureRequest) -> Params {
    super::prepared_config(request, &Lookup::new(None))
        .prepared
        .optional_params
}

#[test]
fn environment_name_reaches_optional_params_as_text() {
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .environment(InteractionEnvironment::Name(String::from("env_1")));

    let optional = prepared_optional(&request);

    assert_eq!(
        optional.get("environment"),
        Some(&JsonValue::Text(String::from("env_1")))
    );
}

#[test]
fn bridge_forwards_model_output_steps_with_assistant_role() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .input(rich_step_input());

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("step context"),
        &request.request(),
    )
    .expect("the bridge returns a response");

    let expected: JsonValue = serde_json::from_str(
        r#"[
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"role": "assistant", "content": [{"type": "output_text", "text": "answer"}]}
        ]"#,
    )
    .expect("the expected responses input parses");
    let calls = operation.calls();
    assert_eq!(calls.len(), 1_usize);
    assert_eq!(calls[0].request.input, Some(expected));
}

#[rstest]
#[case::forbidden(
    "Authorization",
    "provider_affinity_header cannot be an authentication, cookie, or transport header"
)]
#[case::malformed(
    "bad header",
    "provider_affinity_header must be a valid HTTP header name"
)]
fn provider_affinity_header_is_validated_before_lookup(
    #[case] header: &str,
    #[case] message: &str,
) {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .kwarg("provider_affinity_header", text(header));

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("affinity context"),
        &request.request(),
    ) else {
        panic!("the affinity header is rejected");
    };

    assert!(matches!(failure.error, InteractionCreateError::Affinity(_)));
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("a bad affinity header is a bad request");
    };
    assert_eq!(details.message, message);
    assert_eq!(details.status.0, 400_u16);
    assert_eq!(
        details.body_param.as_deref(),
        Some("provider_affinity_header")
    );
    assert!(lookup.seen().is_empty());
    assert!(config.environments().is_empty());
    assert!(operation.calls().is_empty());
}

#[test]
fn provider_affinity_header_must_be_text() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .kwarg("provider_affinity_header", Json::Bool(true));

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("affinity type context"),
        &request.request(),
    ) else {
        panic!("a non-text affinity header is rejected");
    };

    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("a non-text affinity header is a bad request");
    };
    assert_eq!(
        details.message,
        "litellm_params.provider_affinity_header must be a string"
    );
    assert_eq!(
        details.body_param.as_deref(),
        Some("provider_affinity_header")
    );
    assert!(operation.calls().is_empty());
}

#[test]
fn valid_provider_affinity_header_reaches_dispatch() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("provider_affinity_header", text("x-session-id"));

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("valid affinity context"),
        &request.request(),
    )
    .expect("a valid affinity header reaches the bridge");

    let calls = operation.calls();
    assert_eq!(calls.len(), 1_usize);
    assert_eq!(
        calls[0].request.passthrough.get("provider_affinity_header"),
        Some(&JsonValue::Text(String::from("x-session-id")))
    );
}

fn assert_duplicate_rejected(
    request: &FixtureRequest,
    field: &str,
    operation: &Operation,
    lookup: &Lookup,
) {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();

    let Err(failure) = create(
        harness.deps(&context),
        lookup,
        operation,
        String::from("duplicate context"),
        &request.request(),
    ) else {
        panic!("the duplicate argument is rejected");
    };

    assert!(matches!(
        &failure.error,
        InteractionCreateError::DuplicateArgument { field: found } if *found == field
    ));
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("a duplicate argument is a bad request");
    };
    assert_eq!(
        details.message,
        format!("{field} was supplied both as a named argument and in kwargs")
    );
    assert_eq!(details.status.0, 400_u16);
    assert_eq!(details.body_param.as_deref(), Some(field));
    assert!(lookup.seen().is_empty());
    assert!(operation.calls().is_empty());
}

#[test]
fn duplicate_stream_argument_is_rejected_before_overlay() {
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("stream", Json::Bool(true));
    request.stream = Some(false);
    let operation = Operation::new();
    let lookup = Lookup::new(None);

    assert_duplicate_rejected(&request, "stream", &operation, &lookup);
}

#[test]
fn duplicate_model_argument_is_rejected_before_overlay() {
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("model", text("other-model"));
    let operation = Operation::new();
    let lookup = Lookup::new(None);

    assert_duplicate_rejected(&request, "model", &operation, &lookup);
}

fn assert_limit_class(class: &ErrorClass, status: u16, kind: &str, param: &str, code: &str) {
    let ErrorClass::Api(details) = class else {
        panic!("a collection limit is an API error");
    };
    assert_eq!(details.status, status);
    assert_eq!(details.context.body_type.as_deref(), Some(kind));
    assert_eq!(details.context.body_param.as_deref(), Some(param));
    assert_eq!(details.context.body_code.as_deref(), Some(code));
}

#[test]
fn request_json_limit_accepts_exact_size_and_rejects_one_more_byte() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default().model("openai/gpt-4o");
    harness.limits.max_json_bytes = 19_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact bytes"),
        &request.request(),
    )
    .expect("the exact payload size is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_json_bytes = 18_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many bytes"),
        &request.request(),
    ) else {
        panic!("one byte over the limit is rejected");
    };

    assert_limit_class(
        &failure.class,
        413,
        "invalid_request_error",
        "body",
        "request_too_large",
    );
    assert_eq!(operation.calls().len(), 1_usize);
    assert!(lookup.seen().is_empty());
}

fn header_request() -> FixtureRequest {
    let mut request = FixtureRequest::default().model("openai/gpt-4o");
    request
        .extra_headers
        .insert(String::from("x-test"), String::from("abcdef"));
    request
}

fn single_item_request() -> FixtureRequest {
    FixtureRequest::default()
        .model("openai/gpt-4o")
        .kwarg("tag", text("x"))
}

#[test]
fn request_header_limit_accepts_exact_size_and_rejects_one_more_byte() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = header_request();
    harness.limits.max_event_bytes = 12_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact headers"),
        &request.request(),
    )
    .expect("the exact header size is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_event_bytes = 11_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many header bytes"),
        &request.request(),
    ) else {
        panic!("one header byte over the limit is rejected");
    };

    assert_limit_class(
        &failure.class,
        502,
        "bad_gateway",
        "stream",
        "event_too_large",
    );
    assert_eq!(operation.calls().len(), 1_usize);
}

#[test]
fn request_collection_limit_accepts_exact_count_and_rejects_overflow() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = single_item_request();
    harness.limits.max_items = 1_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact items"),
        &request.request(),
    )
    .expect("the exact item count is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_items = 0_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many items"),
        &request.request(),
    ) else {
        panic!("one item over the limit is rejected");
    };

    assert_limit_class(
        &failure.class,
        400,
        "invalid_request_error",
        "input",
        "too_many_items",
    );
    assert_eq!(operation.calls().len(), 1_usize);
}

#[test]
fn native_request_limit_rejects_before_lookup_or_transform() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.limits.max_json_bytes = 0_usize;
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("native limit context"),
        &request.request(),
    ) else {
        panic!("the oversized native request is rejected");
    };

    assert_limit_class(
        &failure.class,
        413,
        "invalid_request_error",
        "body",
        "request_too_large",
    );
    assert!(lookup.seen().is_empty());
    assert!(config.environments().is_empty());
    assert!(config.transforms().is_empty());
    assert!(config.calls().is_empty());
    assert!(operation.calls().is_empty());
}

#[tokio::test]
async fn async_bridge_limit_rejects_before_dispatch() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    harness.limits.max_items = 0_usize;
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .kwarg("tag", text("x"));
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let Err(failure) = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        String::from("async limit context"),
        &request.request(),
    )
    .await
    else {
        panic!("the oversized async request is rejected");
    };

    assert_limit_class(
        &failure.class,
        400,
        "invalid_request_error",
        "input",
        "too_many_items",
    );
    assert!(operation.calls().is_empty());
}

#[test]
fn sync_create_strips_and_ignores_the_acreate_flag() {
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("acreate_interaction", Json::Bool(true));
    let prepared = super::prepared_config(&request, &Lookup::new(None)).prepared;
    assert!(!prepared.extras.contains_key("acreate_interaction"));
    assert!(
        !prepared
            .failure
            .completion_kwargs
            .contains_key("acreate_interaction")
    );
    assert!(
        !prepared
            .failure
            .extra_kwargs
            .contains_key("acreate_interaction")
    );
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("flag context"),
        &request.request(),
    )
    .expect("the bridge returns a response");

    let calls = operation.calls();
    assert_eq!(calls.len(), 1_usize);
    assert!(!calls[0].asynchronous);
}

fn assert_configured_destination(config: &Config, api_base: &str) {
    let environments = config.environments();
    let [environment] = environments.as_slice() else {
        panic!("the native config validates one environment");
    };
    let params = environment
        .litellm_params
        .as_ref()
        .expect("the environment sees litellm params");
    assert_param_texts(
        params,
        &[("api_base", api_base), ("api_key", "trusted-key")],
    );
    let transforms = config.transforms();
    let [transform] = transforms.as_slice() else {
        panic!("the native config transforms one request");
    };
    assert_param_texts(
        &transform.litellm_params,
        &[("api_base", api_base), ("api_key", "trusted-key")],
    );
    let rendered = format!("{transform:?}");
    assert!(!rendered.contains("malicious.invalid"));
    assert!(!rendered.contains("malicious-key"));
}

#[test]
fn request_kwargs_cannot_replace_the_native_endpoint() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let serving =
        serve(reply("200 OK", &[], INTERACTION_BODY), Duration::ZERO).expect("the fixture serves");
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "trusted-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .kwarg("api_base", text("http://malicious.invalid"))
        .kwarg("api_key", text("malicious-key"));

    let answer = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("destination context"),
        &request.request(),
    )
    .expect("the configured endpoint serves the request");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    serving.finish().expect("the fixture exits");
    assert_configured_destination(&config, &api_base);
}
