#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the full param fixture and the corpus replay read as one table of values"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;

use crate::loader::{ConfigError, ConfigLoader, parse_view};
use crate::sections::Section as _;
use crate::sections::deployment_request_params::text_params::TextDefaults;
use crate::sections::deployment_request_params::{DeploymentRequestParams, Settings};
use crate::sections::settings::JsonValue;

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.deployment_request_params)
}

fn effort(value: &str) -> DeploymentRequestParams {
    DeploymentRequestParams {
        reasoning_effort: Some(value.to_owned()),
        temperature: None,
        top_p: None,
        choice_count: None,
        stop: None,
        max_tokens: None,
        max_completion_tokens: None,
        presence_penalty: None,
        frequency_penalty: None,
        logit_bias: None,
        user: None,
        size: None,
        quality: None,
        style: None,
        image_config: None,
        response_format: None,
        seed: None,
        guardrails: None,
        tools: None,
        tool_choice: None,
        parallel_tool_calls: None,
        logprobs: None,
        top_logprobs: None,
        modalities: None,
        prediction: None,
        audio: None,
        functions: None,
        function_call: None,
        thinking: None,
        web_search_options: None,
        service_tier: None,
        prompt_cache_key: None,
        prompt_cache_retention: None,
        safety_identifier: None,
        verbosity: None,
        store: None,
        metadata: None,
        reasoning: None,
        output_config: None,
        extra_body: None,
        text: TextDefaults::default(),
    }
}

fn number(text: &str) -> Number {
    text.parse().expect("a test number")
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn object(entries: &[(&str, Json)]) -> Json {
    Json::Object(
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

const EVERY_PARAM: &str = "\
model_list:
  - model_name: full
    litellm_params:
      model: openai/gpt-4o
      reasoning_effort: low
      temperature: 0.2
      top_p: 0.9
      \"n\": 2
      stop: [END]
      max_tokens: 50
      max_completion_tokens: 60
      presence_penalty: 0.5
      frequency_penalty: 0.25
      logit_bias:
        \"50256\": -100
      user: alice
      response_format:
        type: json_object
      seed: 7
      tools:
        - type: function
          function:
            name: lookup
      tool_choice: auto
      parallel_tool_calls: false
      logprobs: true
      top_logprobs: 3
      modalities: [text]
      prediction:
        type: content
        content: hi
      audio:
        voice: alloy
        format: wav
      functions:
        - name: lookup
      function_call: auto
      thinking:
        type: enabled
        budget_tokens: 1024
      web_search_options:
        search_context_size: low
      service_tier: auto
      prompt_cache_key: cache-key
      prompt_cache_retention: 24h
      safety_identifier: user-1
      verbosity: low
      store: true
      metadata:
        team: core
      reasoning:
        effort: low
        summary: auto
      output_config:
        effort: low
        budget_tokens: 1024
      extra_body:
        vendor_flag: true
";

fn full_params() -> DeploymentRequestParams {
    DeploymentRequestParams {
        reasoning_effort: Some("low".to_owned()),
        temperature: Some(number("0.2")),
        top_p: Some(number("0.9")),
        choice_count: Some(2),
        stop: Some(Json::List(vec![text("END")])),
        max_tokens: Some(50),
        max_completion_tokens: Some(60),
        presence_penalty: Some(number("0.5")),
        frequency_penalty: Some(number("0.25")),
        logit_bias: Some(object(&[("50256", Json::Number(number("-100")))])),
        user: Some("alice".to_owned()),
        size: None,
        quality: None,
        style: None,
        image_config: None,
        response_format: Some(object(&[("type", text("json_object"))])),
        seed: Some(7),
        guardrails: None,
        tools: Some(Json::List(vec![object(&[
            ("type", text("function")),
            ("function", object(&[("name", text("lookup"))])),
        ])])),
        tool_choice: Some(text("auto")),
        parallel_tool_calls: Some(false),
        logprobs: Some(true),
        top_logprobs: Some(3),
        modalities: Some(vec!["text".to_owned()]),
        prediction: Some(object(&[
            ("type", text("content")),
            ("content", text("hi")),
        ])),
        audio: Some(object(&[("voice", text("alloy")), ("format", text("wav"))])),
        functions: Some(Json::List(vec![object(&[("name", text("lookup"))])])),
        function_call: Some(text("auto")),
        thinking: Some(object(&[
            ("type", text("enabled")),
            ("budget_tokens", Json::Number(number("1024"))),
        ])),
        web_search_options: Some(object(&[("search_context_size", text("low"))])),
        service_tier: Some("auto".to_owned()),
        prompt_cache_key: Some("cache-key".to_owned()),
        prompt_cache_retention: Some("24h".to_owned()),
        safety_identifier: Some("user-1".to_owned()),
        verbosity: Some("low".to_owned()),
        store: Some(true),
        metadata: Some(object(&[("team", text("core"))])),
        reasoning: Some(object(&[
            ("effort", text("low")),
            ("summary", text("auto")),
        ])),
        output_config: Some(object(&[
            ("effort", text("low")),
            ("budget_tokens", Json::Number(number("1024"))),
        ])),
        extra_body: Some(object(&[("vendor_flag", Json::Bool(true))])),
        text: TextDefaults::default(),
    }
}

#[test]
fn image_defaults_from_env() {
    let source = "
model_list:
  - model_name: plain
  - model_name: image
    litellm_params: {size: os.environ/IMAGE_SIZE, quality: os.environ/QUALITY, style: vivid, imageConfig: {aspectRatio: '1:1'}}
";
    let vars = [("IMAGE_SIZE", "1024x1536"), ("QUALITY", "medium")];
    let rows = settings(source, &vars).unwrap().deployments;
    assert_eq!(rows[0].size, None);
    assert_eq!(rows[0].quality, None);
    assert_eq!(rows[1].size.as_deref(), Some("1024x1536"));
    assert_eq!(rows[1].quality.as_deref(), Some("medium"));
    assert_eq!(rows[1].style.as_deref(), Some("vivid"));
    assert_eq!(
        rows[1].image_config,
        Some(object(&[("aspectRatio", text("1:1"))]))
    );
}

#[test]
fn an_openai_deployment_with_every_request_param_loads() {
    let loaded = settings(EVERY_PARAM, &[]).expect("every request param is a known key");
    assert_eq!(loaded.deployments, [full_params()]);
}

#[rstest]
#[case::tokens("truncate: 0", r#"{"truncate":0}"#)]
#[case::quoted("truncate: '128'", r#"{"truncate":"128"}"#)]
#[case::mode("truncate: os.environ/MODE", r#"{"truncate":"START"}"#)]
#[case::empty("truncate: ''", r#"{"truncate":""}"#)]
#[case::types(
    "embedding_types: [float], embeddingTypes: [binary]",
    r#"{"embedding_types":["float"],"embeddingTypes":["binary"]}"#
)]
#[case::empty_types("embeddingTypes: []", r#"{"embeddingTypes":[]}"#)]
#[case::titan_both(
    "encoding_format: float, embeddingTypes: [binary, float]",
    r#"{"encoding_format":"float","embeddingTypes":["binary","float"]}"#
)]
#[case::encoding_only("encoding_format: base64", r#"{"encoding_format":"base64"}"#)]
#[case::nova_both(
    "dimensions: 1024, embedding_dimension: 256",
    r#"{"dimensions":1024,"embedding_dimension":256}"#
)]
#[case::nova_camel("embeddingDimension: 384", r#"{"embeddingDimension":384}"#)]
#[case::nova_large("embeddingDimension: 3072", r#"{"embeddingDimension":3072}"#)]
#[case::nova_environment(
    "embedding_dimension: os.environ/DIM",
    r#"{"embedding_dimension":1024}"#
)]
#[case::empty_environment(
    "embeddingPurpose: os.environ/EMPTY, embeddingDimension: os.environ/EMPTY",
    "{}"
)]
#[case::dimensions_only("dimensions: 512", r#"{"dimensions":512}"#)]
#[case::purpose(
    "embeddingPurpose: os.environ/PURPOSE",
    r#"{"embeddingPurpose":"TEXT_RETRIEVAL"}"#
)]
#[case::index(
    "embeddingPurpose: GENERIC_INDEX",
    r#"{"embeddingPurpose":"GENERIC_INDEX"}"#
)]
#[case::retrieval(
    "embeddingPurpose: GENERIC_RETRIEVAL",
    r#"{"embeddingPurpose":"GENERIC_RETRIEVAL"}"#
)]
#[case::image(
    "embeddingPurpose: IMAGE_RETRIEVAL",
    r#"{"embeddingPurpose":"IMAGE_RETRIEVAL"}"#
)]
#[case::video(
    "embeddingPurpose: VIDEO_RETRIEVAL",
    r#"{"embeddingPurpose":"VIDEO_RETRIEVAL"}"#
)]
#[case::document(
    "embeddingPurpose: DOCUMENT_RETRIEVAL",
    r#"{"embeddingPurpose":"DOCUMENT_RETRIEVAL"}"#
)]
#[case::audio(
    "embeddingPurpose: AUDIO_RETRIEVAL",
    r#"{"embeddingPurpose":"AUDIO_RETRIEVAL"}"#
)]
#[case::classification(
    "embeddingPurpose: CLASSIFICATION",
    r#"{"embeddingPurpose":"CLASSIFICATION"}"#
)]
#[case::clustering("embeddingPurpose: CLUSTERING", r#"{"embeddingPurpose":"CLUSTERING"}"#)]
#[case::unset(
    "truncate: null, embeddingTypes: null, embeddingPurpose: null, embeddingDimension: null",
    "{}"
)]
fn embedding_default_wire_types(#[case] options: &str, #[case] expected: &str) {
    let source = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{model: huggingface/org/embed, {options}}}"
    );
    let loaded = settings(
        &source,
        &[
            ("MODE", "START"),
            ("PURPOSE", "TEXT_RETRIEVAL"),
            ("DIM", "1024"),
            ("EMPTY", ""),
        ],
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&loaded.embeddings[0]).unwrap(),
        serde_json::from_str::<JsonValue>(expected).unwrap()
    );
}

const TITAN: &str = "amazon.titan-embed-text-v2:0";
const NOVA: &str = "amazon.nova-2-multimodal-embed-v1";

#[rstest]
#[case::titan_native_wins(TITAN, "encoding_format: float, embeddingTypes: [binary, float]", &[], (false, false), r#"{"embeddingTypes":["binary","float"]}"#)]
#[case::nova_native_wins(NOVA, "dimensions: 1024, embedding_dimension: 256", &[], (false, false), r#"{"embedding_dimension":256}"#)]
#[case::titan_request(TITAN, "encoding_format: float, dimensions: 512", &["embeddingTypes", "encoding_format", "dimensions"], (true, false), r#"{"dimensions":512}"#)]
#[case::nova_request(NOVA, "encoding_format: float, dimensions: 1024", &["embedding_dimension", "encoding_format", "dimensions"], (false, true), r#"{"encoding_format":"float"}"#)]
#[case::alias_only(NOVA, "dimensions: 1024", &["encoding_format", "dimensions"], (false, false), r#"{"dimensions":1024}"#)]
#[case::cohere("cohere.embed-v4:0", "encoding_format: float, dimensions: 1024", &["encoding_format", "dimensions", "embeddingTypes", "embedding_dimension"], (false, false), r#"{"encoding_format":"float","dimensions":1024}"#)]
#[case::titan_other_key(TITAN, "dimensions: 1024, embedding_dimension: 256", &["dimensions"], (false, false), r#"{"dimensions":1024,"embedding_dimension":256}"#)]
#[case::nova_other_key(NOVA, "encoding_format: float, embeddingTypes: [binary]", &["encoding_format"], (false, false), r#"{"encoding_format":"float","embeddingTypes":["binary"]}"#)]
#[case::async_titan("async_invoke/amazon.titan-embed-text-v2:0", "encoding_format: float, embeddingTypes: [binary]", &["encoding_format"], (true, false), r#"{"embeddingTypes":["binary"]}"#)]
#[case::cohere_types("cohere.embed-v4:0", "encoding_format: float, dimensions: 1024, embedding_types: [int8]", &["encoding_format", "dimensions"], (true, false), r#"{"dimensions":1024, "embedding_types":["int8"]}"#)]
#[case::cohere_size("cohere.embed-v4:0", "encoding_format: float, dimensions: 1024, output_dimension: 512", &["encoding_format", "dimensions"], (false, true), r#"{"encoding_format":"float", "output_dimension":512}"#)]
#[case::cohere_request("cohere.embed-v4:0", "encoding_format: float, dimensions: 1024", &["embedding_types", "output_dimension"], (false, false), "{}")]
fn bedrock_overrides_follow_the_selected_defaults_and_request(
    #[case] model: &str,
    #[case] options: &str,
    #[case] request: &[&str],
    #[case] suppressed: (bool, bool),
    #[case] expected: &str,
) {
    let source = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{model: 'bedrock/{model}', {options}}}"
    );
    let mut defaults = settings(&source, &[]).unwrap().embeddings.pop().unwrap();
    assert_eq!(
        defaults.bedrock_overrides(model, &|key| request.contains(&key)),
        suppressed
    );
    assert_eq!(
        serde_json::to_value(defaults).unwrap(),
        serde_json::from_str::<JsonValue>(expected).unwrap()
    );
}

#[test]
fn unsupported_native_environment_value_names_the_field() {
    let source = "model_list:\n- model_name: emb\n  litellm_params: {model: bedrock/amazon.nova-2-multimodal-embed-v1, embeddingPurpose: os.environ/PURPOSE}";
    let error = settings(source, &[("PURPOSE", "OTHER")]).unwrap_err();
    assert_eq!(
        error_path(&error),
        "model_list.0.litellm_params.embeddingPurpose"
    );
}

#[test]
fn reads_each_deployments_reasoning_effort_in_file_order() {
    let source = "\
model_list:
  - model_name: low
    litellm_params:
      model: openai/gpt-5-low
      reasoning_effort: low
  - model_name: luna
    litellm_params:
      model: openai/gpt-6-luna
      reasoning_effort: none
  - model_name: high
    litellm_params:
      model: openai/gpt-5-high
      reasoning_effort: high
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [effort("low"), effort("none"), effort("high")]
    );
}

#[test]
fn resolves_an_environment_reference() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      reasoning_effort: os.environ/REASONING_EFFORT\n";
    let loaded = settings(source, &[("REASONING_EFFORT", "medium")]).unwrap();
    assert_eq!(loaded.deployments, [effort("medium")]);
    match settings(source, &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "REASONING_EFFORT");
            assert_eq!(path, "model_list.0.litellm_params.reasoning_effort");
        }
        other => panic!("a missing variable should fail the load, got {other:?}"),
    }
}

#[test]
fn resolves_numbers_strings_and_flags_from_the_environment() {
    let source = "\
model_list:
  - model_name: probe
    litellm_params:
      model: openai/probe
      temperature: os.environ/TEMPERATURE
      max_tokens: os.environ/MAX_TOKENS
      \"n\": os.environ/CHOICES
      seed: os.environ/SEED
      user: os.environ/USER
      parallel_tool_calls: os.environ/PARALLEL
";
    let variables = [
        ("TEMPERATURE", "0.4"),
        ("MAX_TOKENS", "100"),
        ("CHOICES", "2"),
        ("SEED", "-1"),
        ("USER", "alice"),
        ("PARALLEL", "true"),
    ];
    let loaded = settings(source, &variables).unwrap();
    assert_eq!(
        loaded.deployments,
        [DeploymentRequestParams {
            reasoning_effort: None,
            temperature: Some(number("0.4")),
            top_p: None,
            choice_count: Some(2),
            stop: None,
            max_tokens: Some(100),
            max_completion_tokens: None,
            presence_penalty: None,
            frequency_penalty: None,
            logit_bias: None,
            user: Some("alice".to_owned()),
            size: None,
            quality: None,
            style: None,
            image_config: None,
            response_format: None,
            seed: Some(-1),
            guardrails: None,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: Some(true),
            logprobs: None,
            top_logprobs: None,
            modalities: None,
            prediction: None,
            audio: None,
            functions: None,
            function_call: None,
            thinking: None,
            web_search_options: None,
            service_tier: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            safety_identifier: None,
            verbosity: None,
            store: None,
            metadata: None,
            reasoning: None,
            output_config: None,
            extra_body: None,
            text: TextDefaults::default(),
        }]
    );
}

#[test]
fn an_empty_variable_leaves_a_flag_unset() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      store: os.environ/STORE\n";
    let loaded = settings(source, &[("STORE", "")]).unwrap();
    assert_eq!(loaded.deployments, [DeploymentRequestParams::default()]);
}

#[test]
fn a_missing_variable_for_a_number_names_its_path() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      temperature: os.environ/ABSENT_TEMPERATURE\n";
    match settings(source, &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "ABSENT_TEMPERATURE");
            assert_eq!(path, "model_list.0.litellm_params.temperature");
        }
        other => panic!("a missing variable should fail the load, got {other:?}"),
    }
}

#[test]
fn a_null_or_absent_param_is_none() {
    let source = "\
model_list:
  - model_name: nulled
    litellm_params:
      model: openai/nulled
      reasoning_effort: null
      temperature: null
      top_p: null
      \"n\": null
      stop: null
      max_tokens: null
      max_completion_tokens: null
      presence_penalty: null
      frequency_penalty: null
      logit_bias: null
      user: null
      size: null
      quality: null
      response_format: null
      seed: null
      guardrails: null
      tools: null
      tool_choice: null
      parallel_tool_calls: null
      logprobs: null
      top_logprobs: null
      modalities: null
      prediction: null
      audio: null
      functions: null
      function_call: null
      thinking: null
      web_search_options: null
      service_tier: null
      prompt_cache_key: null
      prompt_cache_retention: null
      safety_identifier: null
      verbosity: null
      store: null
      metadata: null
      reasoning: null
      output_config: null
      extra_body: null
  - model_name: unset
    litellm_params:
      model: openai/unset
  - model_name: bare
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [
            DeploymentRequestParams::default(),
            DeploymentRequestParams::default(),
            DeploymentRequestParams::default()
        ]
    );
}

// a bare n key is a YAML boolean to the snapshot, so configs quote it (deviation B10278)
#[test]
fn a_plain_n_key_stops_the_document_snapshot() {
    let source = "\
model_list:
  - model_name: plain
    litellm_params:
      model: openai/plain
      n: 2
";
    assert!(matches!(
        settings(source, &[]),
        Err(ConfigError::Yaml { .. })
    ));
}

#[rstest]
#[case::absent("router_settings: {}\n")]
#[case::empty("model_list: []\n")]
fn a_config_without_deployments_has_an_empty_list(#[case] source: &str) {
    let loaded = settings(source, &[]).unwrap();
    assert!(loaded.deployments.is_empty());
}

#[test]
fn an_empty_string_is_kept_as_configured() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      reasoning_effort: \"\"\n      user: \"\"\n";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [DeploymentRequestParams {
            reasoning_effort: Some(String::new()),
            temperature: None,
            top_p: None,
            choice_count: None,
            stop: None,
            max_tokens: None,
            max_completion_tokens: None,
            presence_penalty: None,
            frequency_penalty: None,
            logit_bias: None,
            user: Some(String::new()),
            size: None,
            quality: None,
            style: None,
            image_config: None,
            response_format: None,
            seed: None,
            guardrails: None,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            logprobs: None,
            top_logprobs: None,
            modalities: None,
            prediction: None,
            audio: None,
            functions: None,
            function_call: None,
            thinking: None,
            web_search_options: None,
            service_tier: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            safety_identifier: None,
            verbosity: None,
            store: None,
            metadata: None,
            reasoning: None,
            output_config: None,
            extra_body: None,
            text: TextDefaults::default(),
        }]
    );
}

#[rstest]
#[case::integer("1")]
#[case::flag("true")]
#[case::list("[low]")]
#[case::mapping("{value: low}")]
fn an_effort_that_is_not_a_string_names_its_path(#[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      reasoning_effort: {value}\n"
    );
    match settings(&source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.0.litellm_params.reasoning_effort");
        }
        other => panic!("a non-string effort should be an invalid scalar, got {other:?}"),
    }
}

fn error_path(error: &ConfigError) -> &str {
    match error {
        ConfigError::InvalidScalar { path, .. }
        | ConfigError::InvalidInteger { path, .. }
        | ConfigError::InvalidFloat { path, .. }
        | ConfigError::MissingEnvironment { path, .. } => path,
        other @ (ConfigError::CustomDimensions(_)
        | ConfigError::Environment { .. }
        | ConfigError::Yaml { .. }
        | ConfigError::Unsupported { .. }
        | ConfigError::LoadThread { .. }) => {
            panic!("a wrong type should name its path, got {other:?}")
        }
    }
}

// every scalar param refuses a shape of another kind, and the error names the key it came from
#[rstest]
#[case::temperature("temperature", "true")]
#[case::top_p("top_p", "true")]
#[case::n("n", "[2]")]
#[case::stop_number("stop", "5")]
#[case::stop_element("stop", "[1]")]
#[case::stop_mapping("stop", "{a: b}")]
#[case::logit_bias("logit_bias", "5")]
#[case::response_format("response_format", "5")]
#[case::tools_scalar("tools", "5")]
#[case::tools_mapping("tools", "{a: b}")]
#[case::tool_choice("tool_choice", "5")]
#[case::prediction("prediction", "5")]
#[case::audio("audio", "5")]
#[case::functions("functions", "5")]
#[case::function_call("function_call", "5")]
#[case::thinking("thinking", "5")]
#[case::web_search_options("web_search_options", "5")]
#[case::max_tokens("max_tokens", "true")]
#[case::max_completion_tokens("max_completion_tokens", "[60]")]
#[case::presence_penalty("presence_penalty", "[0.5]")]
#[case::frequency_penalty("frequency_penalty", "[0.25]")]
#[case::user("user", "1")]
#[case::size("size", "512")]
#[case::quality("quality", "[high]")]
#[case::style("style", "[vivid]")]
#[case::image_config("imageConfig", "5")]
#[case::seed("seed", "true")]
#[case::parallel_tool_calls("parallel_tool_calls", "1")]
#[case::logprobs("logprobs", "1")]
#[case::top_logprobs("top_logprobs", "[3]")]
#[case::modalities("modalities", "text")]
#[case::service_tier("service_tier", "1")]
#[case::prompt_cache_key("prompt_cache_key", "1")]
#[case::prompt_cache_retention("prompt_cache_retention", "1")]
#[case::safety_identifier("safety_identifier", "1")]
#[case::verbosity("verbosity", "1")]
#[case::store("store", "1")]
#[case::reasoning("reasoning", "5")]
#[case::output_config("output_config", "[low]")]
#[case::guardrails_scalar("guardrails", "name")]
#[case::guardrails_object("guardrails", "{name: output}")]
#[case::extra_body("extra_body", "5")]
#[case::max_tokens_negative("max_tokens", "-1")]
#[case::seed_fractional("seed", "1.5")]
#[case::truncate_flag("truncate", "true")]
#[case::truncate_fraction("truncate", "1.5")]
#[case::truncate_list("truncate", "[128]")]
#[case::titan_types("embeddingTypes", "binary")]
#[case::titan_unknown("embeddingTypes", "[float, int8]")]
#[case::titan_case("embeddingTypes", "[BINARY]")]
#[case::nova_purpose("embeddingPurpose", "4")]
#[case::nova_unknown("embeddingPurpose", "SEMANTIC_SEARCH")]
#[case::nova_case("embeddingPurpose", "text_retrieval")]
#[case::nova_empty("embeddingPurpose", "''")]
#[case::nova_dimension("embeddingDimension", "true")]
#[case::nova_decimal("embeddingDimension", "256.0")]
#[case::nova_unsupported("embeddingDimension", "512")]
#[case::nova_alias("embedding_dimension", "255")]
#[case::best_of_fraction("best_of", "1.5")]
#[case::best_of_flag("best_of", "true")]
#[case::echo_number("echo", "1")]
#[case::allowlist_text("allowed_openai_params", "temperature")]
fn a_wrong_type_names_its_path(#[case] key: &str, #[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      {key}: {value}\n"
    );
    let error = settings(&source, &[]).unwrap_err();
    assert_eq!(
        error_path(&error),
        format!("model_list.0.litellm_params.{key}")
    );
}

// the anthropic option view refuses a scalar metadata earlier; this section's own refusal names the config path
#[test]
fn a_metadata_that_is_not_a_mapping_is_refused_with_its_path() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      metadata: 5\n";
    let (raw, _ignored) =
        parse_view::<super::Raw>(source).expect("this section reads metadata as any JSON");
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let error = raw.convert(&lookup).unwrap_err();
    assert_eq!(error_path(&error), "model_list.0.litellm_params.metadata");
}

#[test]
fn a_wrong_type_on_a_later_deployment_names_its_index() {
    let source = "\
model_list:
  - model_name: first
    litellm_params:
      model: openai/first
      reasoning_effort: low
  - model_name: second
    litellm_params:
      model: openai/second
      reasoning_effort: 1
";
    match settings(source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.1.litellm_params.reasoning_effort");
        }
        other => panic!("a non-string effort should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_shipped_gpt_6_luna_deployment_loads_without_the_unsupported_error() {
    let source = "\
model_list:
  - model_name: gpt-6-luna
    litellm_params:
      model: openai/gpt-6-luna
      reasoning_effort: none
      api_key: os.environ/OPENAI_API_KEY
";
    let lookup = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-test".to_owned())]);
    let loader = ConfigLoader { lookup };
    let config = match loader.load(source) {
        Ok(config) => config,
        Err(ConfigError::Unsupported { paths }) => {
            panic!("a deployment reasoning_effort should be a known key, got {paths:?}")
        }
        Err(error) => panic!("a deployment reasoning_effort should load, got {error}"),
    };
    assert_eq!(
        config.sections.deployment_request_params.deployments,
        [effort("none")]
    );
}

#[test]
fn guardrails_follow_deployment() {
    let source = "\
model_list:
  - model_name: plain
    litellm_params:
      model: openai/whisper-1
  - model_name: empty
    litellm_params:
      model: openai/whisper-1
      guardrails: []
  - model_name: scanned
    litellm_params:
      model: openai/whisper-1
      guardrails: [first, second]
";
    let loaded = settings(source, &[]).unwrap();
    let lists: Vec<_> = loaded
        .deployments
        .into_iter()
        .map(|params| params.guardrails)
        .collect();
    assert_eq!(
        lists,
        [
            None,
            Some(Json::List(vec![])),
            Some(Json::List(vec![text("first"), text("second")])),
        ]
    );
}

// an unknown deployment param must not ride along with the params this section reads
#[test]
fn an_unknown_litellm_param_stays_unsupported() {
    let source = "\
model_list:
  - model_name: probe
    litellm_params:
      model: openai/probe
      reasoning_effort: low
      guardrails: [transcript-output]
      max_agentic_loop: 5
";
    match settings(source, &[]) {
        Err(ConfigError::Unsupported { paths }) => {
            assert_eq!(
                paths,
                &["model_list.0.litellm_params.max_agentic_loop".to_owned()]
            );
        }
        other => panic!("an unknown litellm_params key should stay unsupported, got {other:?}"),
    }
}

// the text options load onto their own row from YAML or the environment, and a misspelled neighbour stays unknown
#[rstest]
#[case::literal("2", "true", &[])]
#[case::environment("os.environ/BEST_OF", "os.environ/ECHO", &[("BEST_OF", "2"), ("ECHO", "yes")])]
fn text_deployment_params(
    #[case] best_of: &str,
    #[case] echo: &str,
    #[case] variables: &[(&str, &str)],
) {
    let source = format!(
        "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/plain\n  - model_name: text\n    litellm_params:\n      model: text-completion-openai/gpt-3.5-turbo-instruct\n      best_of: {best_of}\n      echo: {echo}\n      allowed_openai_params: [temperature]\n"
    );
    let loaded = settings(&source, variables).unwrap();
    let configured = TextDefaults {
        api_version: None,
        best_of: Some(2),
        echo: Some(true),
        allowed_openai_params: Some(vec!["temperature".to_owned()]),
    };
    let rows: Vec<_> = loaded
        .deployments
        .iter()
        .map(|row| row.text.clone())
        .collect();
    assert_eq!(rows, [TextDefaults::default(), configured]);
    let misspelled = source.replace("      best_of:", "      best_off: 3\n      best_of:");
    match settings(&misspelled, variables) {
        Err(ConfigError::Unsupported { paths }) => {
            assert_eq!(paths, &["model_list.1.litellm_params.best_off".to_owned()]);
        }
        other => panic!("a misspelled text param should stay unsupported, got {other:?}"),
    }
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/deployment-request-params-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every deployment-request-params seed loads");
    let loaded = config.sections.deployment_request_params.deployments;
    match path.file_name().and_then(OsStr::to_str) {
        Some("deployment-request-params-efforts.yaml") => {
            assert_eq!(loaded, [effort("low"), effort("none"), effort("high")]);
        }
        Some("deployment-request-params-null.yaml") => {
            assert_eq!(
                loaded,
                [
                    DeploymentRequestParams::default(),
                    DeploymentRequestParams::default(),
                    DeploymentRequestParams::default()
                ]
            );
        }
        Some("deployment-request-params-all-openai.yaml") => {
            assert_eq!(loaded, [full_params()]);
        }
        Some("deployment-request-params-all-null.yaml") => {
            assert_eq!(loaded, [DeploymentRequestParams::default()]);
        }
        Some("deployment-request-params-all-bedrock.yaml") => {
            assert_eq!(
                loaded,
                [
                    DeploymentRequestParams {
                        reasoning_effort: None,
                        temperature: None,
                        top_p: None,
                        choice_count: None,
                        stop: Some(Json::List(vec![text("END")])),
                        max_tokens: None,
                        max_completion_tokens: None,
                        presence_penalty: None,
                        frequency_penalty: None,
                        logit_bias: None,
                        user: None,
                        size: None,
                        quality: None,
                        style: None,
                        image_config: None,
                        response_format: None,
                        seed: None,
                        guardrails: None,
                        tools: None,
                        tool_choice: None,
                        parallel_tool_calls: None,
                        logprobs: None,
                        top_logprobs: None,
                        modalities: None,
                        prediction: None,
                        audio: None,
                        functions: None,
                        function_call: None,
                        thinking: None,
                        web_search_options: None,
                        service_tier: None,
                        prompt_cache_key: None,
                        prompt_cache_retention: None,
                        safety_identifier: None,
                        verbosity: None,
                        store: None,
                        metadata: None,
                        reasoning: None,
                        output_config: None,
                        extra_body: None,
                        text: TextDefaults::default(),
                    },
                    DeploymentRequestParams {
                        reasoning_effort: None,
                        temperature: None,
                        top_p: None,
                        choice_count: None,
                        stop: Some(text("END")),
                        max_tokens: None,
                        max_completion_tokens: None,
                        presence_penalty: Some(number("0.5")),
                        frequency_penalty: None,
                        logit_bias: None,
                        user: None,
                        size: None,
                        quality: None,
                        style: None,
                        image_config: None,
                        response_format: None,
                        seed: None,
                        guardrails: None,
                        tools: None,
                        tool_choice: None,
                        parallel_tool_calls: None,
                        logprobs: None,
                        top_logprobs: None,
                        modalities: None,
                        prediction: None,
                        audio: None,
                        functions: None,
                        function_call: None,
                        thinking: None,
                        web_search_options: None,
                        service_tier: None,
                        prompt_cache_key: None,
                        prompt_cache_retention: None,
                        safety_identifier: None,
                        verbosity: None,
                        store: None,
                        metadata: None,
                        reasoning: None,
                        output_config: None,
                        extra_body: None,
                        text: TextDefaults::default(),
                    },
                ]
            );
        }
        Some(other) => panic!("unexpected deployment-request-params seed {other}"),
        None => panic!("every corpus seed has a file name"),
    }
}

#[test]
fn azure_version_resolves_on_the_selected_row() {
    let source = "model_list:\n  - model_name: azure-chat\n    litellm_params:\n      model: azure/chat-up\n      api_version: os.environ/AZURE_VERSION\n";
    let loaded = settings(source, &[("AZURE_VERSION", "2024-06-01")]).unwrap();
    let row = loaded.deployments.first().unwrap();
    assert_eq!(row.text.api_version.as_deref(), Some("2024-06-01"));
}
