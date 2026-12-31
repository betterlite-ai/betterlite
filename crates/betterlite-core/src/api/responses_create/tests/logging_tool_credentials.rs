use std::future::Future;

use betterlite_context::non_default_params::Params;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::{RawResponse, ResponsesReply};
use betterlite_openai::sail_common::{SailSettings, extra_body_for_sail};
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_redact::structured::REDACTED;

use super::builders::{body_json, call, field, json, object, prompt_json, run_create, text, tools};
use super::support::{
    Configs, Harness, NoInterception, Nothing, OK_RESPONSE, RecordingBridge, Rig, Seams, Source,
    TestConfig, environment,
};
use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create::deps::{
    ConfigRequest, CreateCapabilities, CreateConfigFactory, ResponsesCreateDeps,
};
use crate::api::responses_create::execute::create;
use crate::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, ExtraBodyRequest,
    Headers, Signed,
};
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_parameters::provider::ResponsesParamProvider;
use crate::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};

const MCP_TOOLS: &str = r#"[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bearer sentinel-0011"},"authorization":"sentinel-0012"}]"#;
const MASKED_TOOLS: &str = r#"[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bear************0011"},"authorization":"sent*****0012"}]"#;

// post_call empties additional_args.complete_input_dict on success, and the raw request copy keeps the recorded body
fn raw_logging_harness() -> Harness {
    let mut harness = Harness::new();
    harness.state.request_logging.log_raw_request_response = true;
    harness
}

fn recorded<'state>(harness: &'state Harness, name: &str) -> Option<&'state Json> {
    let Some(Json::Object(typed)) = harness
        .state
        .model_call_details
        .get("raw_request_typed_dict")
    else {
        return None;
    };
    let Some(Json::Object(body)) = typed.get("raw_request_body") else {
        return None;
    };
    body.get(name)
}

#[tokio::test]
async fn responses_logging_masks_tool_credentials() {
    let rig = Rig::new();
    rig.wire.queue(200, OK_RESPONSE);
    let gateway = NoInterception;
    let bridge = RecordingBridge::new(&rig.events);
    let nothing = Nothing;
    let seams = Seams::new(&rig, &nothing, &gateway, &bridge);
    let mut request = call("openai/gpt-4o");
    request.tools = Some(tools(MCP_TOOLS));
    request.extra_body = Some(object(&prompt_json(r#"{"api_key":"sentinel-0013"}"#)));
    let mut harness = raw_logging_harness();
    run_create(&seams.deps(), &request, &mut harness)
        .await
        .expect("the create with an MCP tool answers");
    let state = &harness.state;
    assert_eq!(
        state.optional_params.get("tools"),
        Some(&json(MASKED_TOOLS))
    );
    assert_eq!(state.litellm_params.get("tools"), Some(&json(MASKED_TOOLS)));
    assert_eq!(
        state.model_call_details.get("tools"),
        Some(&json(MASKED_TOOLS))
    );
    assert!(!format!("{:?}", state.optional_params).contains("sentinel"));
    assert!(!format!("{:?}", state.litellm_params).contains("sentinel"));
    assert!(!format!("{:?}", state.model_call_details).contains("sentinel"));
    assert_eq!(recorded(&harness, "tools"), Some(&json(MASKED_TOOLS)));
    assert_eq!(
        recorded(&harness, "api_key"),
        Some(&Json::Text(String::from("sent*****0013")))
    );
    let body = object(&body_json(&rig.wire.requests()[0]));
    assert_eq!(field(&body, "tools"), &prompt_json(MCP_TOOLS));
    assert_eq!(text(&body, "api_key"), "sentinel-0013");
}

#[tokio::test]
async fn merged_mcp_object_masks_authorization_and_keeps_function_schemas() {
    let rig = Rig::new();
    rig.wire.queue(200, OK_RESPONSE);
    let gateway = NoInterception;
    let bridge = RecordingBridge::new(&rig.events);
    let nothing = Nothing;
    let seams = Seams::new(&rig, &nothing, &gateway, &bridge);
    let servers = r#"{"docs":{"authorization_token":"sentinel-0017","name":"docs"}}"#;
    let schema = r#"[{"type":"function","name":"lookup","parameters":{"type":"object","properties":{"query":{"type":"object","properties":{"filter":{"type":"object","properties":{"value":{"type":"array","items":{"type":"string"}}}}}}}}}]"#;
    let mut request = call("openai/gpt-4o");
    request.extra_body = Some(Object::from([
        ("mcp_servers".to_owned(), prompt_json(servers)),
        ("tools".to_owned(), prompt_json(schema)),
    ]));
    let mut harness = raw_logging_harness();
    run_create(&seams.deps(), &request, &mut harness)
        .await
        .unwrap();
    assert_eq!(
        recorded(&harness, "mcp_servers"),
        Some(&json(
            r#"{"docs":{"authorization_token":"sent*****0017","name":"docs"}}"#
        ))
    );
    assert_eq!(recorded(&harness, "tools"), Some(&json(schema)));
    assert!(!format!("{:?}", harness.state.model_call_details).contains("sentinel"));
    let body = object(&body_json(&rig.wire.requests()[0]));
    assert_eq!(field(&body, "mcp_servers"), &prompt_json(servers));
    assert_eq!(field(&body, "tools"), &prompt_json(schema));
}

#[tokio::test]
async fn oversized_extra_body_field_is_redacted_in_the_record() {
    let rig = Rig::new();
    rig.wire.queue(200, OK_RESPONSE);
    let gateway = NoInterception;
    let bridge = RecordingBridge::new(&rig.events);
    let nothing = Nothing;
    let seams = Seams::new(&rig, &nothing, &gateway, &bridge);
    let notes = "n".repeat(500_000);
    let mut request = call("openai/gpt-4o");
    request.extra_body = Some(Object::from([(
        String::from("notes"),
        PromptJson::Text(notes.clone()),
    )]));
    let mut harness = raw_logging_harness();
    run_create(&seams.deps(), &request, &mut harness)
        .await
        .expect("a field past the masker's work budget still reaches the provider");
    assert_eq!(
        recorded(&harness, "notes"),
        Some(&Json::Text(REDACTED.to_owned()))
    );
    let body = object(&body_json(&rig.wire.requests()[0]));
    assert_eq!(text(&body, "notes"), notes);
}

#[tokio::test]
async fn extra_body_integer_past_u64_reaches_the_record_and_the_provider() {
    let rig = Rig::new();
    rig.wire.queue(200, OK_RESPONSE);
    let gateway = NoInterception;
    let bridge = RecordingBridge::new(&rig.events);
    let nothing = Nothing;
    let seams = Seams::new(&rig, &nothing, &gateway, &bridge);
    let mut request = call("openai/gpt-4o");
    request.extra_body = Some(object(&prompt_json(r#"{"trace_id":18446744073709551616}"#)));
    let mut harness = raw_logging_harness();
    run_create(&seams.deps(), &request, &mut harness)
        .await
        .expect("an integer past u64 in extra_body still reaches the provider");
    assert_eq!(
        recorded(&harness, "trace_id"),
        Some(&json("18446744073709551616"))
    );
    let body = object(&body_json(&rig.wire.requests()[0]));
    assert_eq!(
        field(&body, "trace_id"),
        &prompt_json("18446744073709551616")
    );
}

struct SailConfig {
    inner: TestConfig,
}

impl CreateConfig for SailConfig {
    fn validate_environment(
        &self,
        headers: Headers,
        model: &str,
        params: &CreateParams,
    ) -> impl Future<Output = Result<Headers, ConfigFailure>> + Send {
        self.inner.validate_environment(headers, model, params)
    }

    fn complete_url(
        &self,
        params: &CreateParams,
    ) -> impl Future<Output = Result<String, ConfigFailure>> + Send {
        self.inner.complete_url(params)
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        self.inner.transform_request(request)
    }

    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        self.inner.normalize_request(data)
    }

    fn transform_extra_body(
        &self,
        request: &ExtraBodyRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        extra_body_for_sail(
            request.extra_body,
            request.request.get("metadata"),
            request.model,
            false,
            &SailSettings::default(),
        )
        .map_err(ConfigFailure::new)
    }

    fn sign_request(&self, request: &CreateSignRequest<'_>) -> Result<Signed, ConfigFailure> {
        self.inner.sign_request(request)
    }

    fn transform_response(
        &self,
        reply: &RawResponse<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<ResponsesReply, ConfigFailure> {
        self.inner.transform_response(reply, state, env)
    }

    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        self.inner.error_class(message, status_code, headers)
    }
}

impl ResponsesParamProvider for SailConfig {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn supported_params(&self, model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        self.inner.supported_params(model)
    }

    fn map_params(
        &self,
        params: &Params,
        model: &str,
        drop_params: bool,
    ) -> Result<Params, Self::Error> {
        self.inner.map_params(params, model, drop_params)
    }
}

impl CreateCapabilities for SailConfig {
    fn supports_native_file_search(&self) -> bool {
        self.inner.supports_native_file_search()
    }

    fn should_fake_stream(
        &self,
        model: &str,
        stream: Option<bool>,
        custom_llm_provider: &str,
    ) -> bool {
        self.inner
            .should_fake_stream(model, stream, custom_llm_provider)
    }
}

struct SailConfigs<'rig> {
    inner: &'rig Configs,
}

impl CreateConfigFactory for SailConfigs<'_> {
    type Provider = SailConfig;

    fn create_config(&self, request: &ConfigRequest<'_>) -> Option<SailConfig> {
        self.inner
            .create_config(request)
            .map(|inner| SailConfig { inner })
    }
}

fn sail_deps<'seams>(
    seams: &Seams<'seams>,
    configs: &'seams SailConfigs<'seams>,
) -> ResponsesCreateDeps<'seams, Source, SailConfigs<'seams>, Nothing, Nothing, ()> {
    let base = seams.deps();
    ResponsesCreateDeps {
        resolver: base.resolver,
        lookup: base.lookup,
        configs,
        source: base.source,
        supplied: None,
        environment: base.environment,
        prompts: base.prompts,
        file_mapping: base.file_mapping,
        hooks: base.hooks,
        interception: base.interception,
        bridge: base.bridge,
        drop_params: base.drop_params,
        reasoning_auto_summary: base.reasoning_auto_summary,
    }
}

#[tokio::test]
async fn sail_recorded_body_keeps_merged_metadata() {
    let rig = Rig::new();
    rig.wire.queue(200, OK_RESPONSE);
    let gateway = NoInterception;
    let bridge = RecordingBridge::new(&rig.events);
    let nothing = Nothing;
    let seams = Seams::new(&rig, &nothing, &gateway, &bridge);
    let configs = SailConfigs {
        inner: &rig.configs,
    };
    let deps = sail_deps(&seams, &configs);
    let mut request = call("openai/gpt-4o");
    // Sail's parameter map turns service_tier flex into this request metadata before transform_extra_body merges it
    request.metadata = Some(json(r#"{"completion_window":"flex"}"#));
    request.extra_body = Some(object(&prompt_json(
        r#"{"metadata":{"api_key":"sentinel-0014"}}"#,
    )));
    let mut harness = raw_logging_harness();
    let env = environment(&harness.redactor, &harness.sink, harness.now);
    let mut log = LogContext {
        state: &mut harness.state,
        env: &env,
    };
    create(&deps, &request, (), &mut log)
        .await
        .expect("the Sail create answers");
    assert_eq!(
        recorded(&harness, "metadata"),
        Some(&json(
            r#"{"api_key":"sent*****0014","completion_window":"flex"}"#
        ))
    );
    let body = object(&body_json(&rig.wire.requests()[0]));
    assert_eq!(
        field(&body, "metadata"),
        &prompt_json(r#"{"api_key":"sentinel-0014","completion_window":"flex"}"#)
    );
}
