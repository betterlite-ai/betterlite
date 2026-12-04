#![cfg(test)]

use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialSource,
};
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_models::decisions::{Extra, Json};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::aliases::keeps;
use super::routing::PARTNER_PREFIXES;
use super::{Entry, Resolution, Route, SelectionRequest, VertexCompletionDispatchError, select};
use crate::vertex_embedding_dispatch::{Pinned, pin};

const ACCOUNT: &str = r#"{"type": "service_account", "client_email": "sa@example.iam", "private_key": "key", "project_id": "object-project"}"#;

fn params(source: &str) -> Extra {
    serde_json::from_str(source).expect("optional params")
}

fn pinned(source: &str) -> Pinned {
    pin(&params(source)).expect("pinned options")
}

fn credentials(text: &str) -> ConfiguredCredentials {
    ConfiguredCredentials::Text(SecretString::from(text.to_owned()))
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

struct Case {
    entry: Entry,
    model: String,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    optional_params: Extra,
    litellm_params: Extra,
    pinned: Pinned,
    acompletion: bool,
}

impl Case {
    fn new(model: &str) -> Self {
        Self {
            entry: Entry::Normal,
            model: model.to_owned(),
            api_base: None,
            api_key: None,
            optional_params: Extra::new(),
            litellm_params: Extra::new(),
            pinned: Pinned::default(),
            acompletion: false,
        }
    }

    fn request(&self) -> SelectionRequest<'_> {
        SelectionRequest {
            entry: self.entry,
            model: &self.model,
            api_base: self.api_base.as_deref(),
            api_key: self.api_key.as_ref(),
            optional_params: &self.optional_params,
            litellm_params: &self.litellm_params,
            pinned: Some(&self.pinned),
            acompletion: self.acompletion,
        }
    }

    fn resolve(&self, settings: &VertexDispatchSettings) -> Resolution {
        select(self.request(), settings).expect("a resolved request")
    }

    fn reject(&self, settings: &VertexDispatchSettings) -> VertexCompletionDispatchError {
        select(self.request(), settings).expect_err("a rejected request")
    }
}

fn resolved(options: &str) -> Resolution {
    let mut case = Case::new("gemini-1.5-pro");
    case.optional_params = params(options);
    case.resolve(&configured())
}

fn rejected(options: &str) -> String {
    let mut case = Case::new("gemini-1.5-pro");
    case.optional_params = params(options);
    case.reject(&VertexDispatchSettings::default()).to_string()
}

// the settings an entry falls back to before its handler supplies an endpoint default
fn configured() -> VertexDispatchSettings {
    VertexDispatchSettings {
        project: Some("settings-project".to_owned()),
        location: Some("settings-location".to_owned()),
        credentials: Some(Box::new(credentials("settings-creds"))),
        generic_api_base: Some("https://settings.example".to_owned()),
        vertex_api_base: Some("https://vertex-settings.example".to_owned()),
        gemini_api_base: Some("https://gemini-settings.example".to_owned()),
        generic_api_key: Some(SecretString::from("settings-key")),
        environment_key: Some(SecretString::from("environment-key")),
        palm_api_key: Some(SecretString::from("palm-key")),
    }
}

#[test]
fn alias_pop_short_circuit() {
    let both = resolved(r#"{"vertex_project": "listed", "vertex_ai_project": "second"}"#);
    assert_eq!(both.project.as_deref(), Some("listed"));
    // the first truthy alias stops the chain before the second pop
    assert!(!both.optional_params.contains_key("vertex_project"));
    assert_eq!(
        both.optional_params.get("vertex_ai_project"),
        Some(&text("second"))
    );

    let first_null = resolved(r#"{"vertex_project": null, "vertex_ai_project": "second"}"#);
    assert_eq!(first_null.project.as_deref(), Some("second"));
    assert!(first_null.optional_params.is_empty());
}

#[test]
fn location_and_credential_alias_order_matches_the_source() {
    let both = resolved(
        r#"{"vertex_location": "first-location", "vertex_ai_location": "second-location", "vertex_credentials": "first-creds", "vertex_ai_credentials": "second-creds"}"#,
    );
    assert_eq!(both.location.as_deref(), Some("first-location"));
    assert_eq!(
        both.credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("first-creds")
    );
    // each chain stops at its first truthy alias, so the second one stays for the handler
    assert_eq!(
        both.optional_params.get("vertex_ai_location"),
        Some(&text("second-location"))
    );
    assert_eq!(
        both.optional_params.get("vertex_ai_credentials"),
        Some(&text("second-creds"))
    );

    let first_null = resolved(r#"{"vertex_location": null, "vertex_ai_location": "second"}"#);
    assert_eq!(first_null.location.as_deref(), Some("second"));
}

#[rstest]
#[case::empty_string(r#"{"vertex_project": "", "vertex_ai_project": "second"}"#)]
#[case::false_bool(r#"{"vertex_project": false, "vertex_ai_project": "second"}"#)]
#[case::zero_number(r#"{"vertex_project": 0, "vertex_ai_project": "second"}"#)]
#[case::empty_list(r#"{"vertex_project": [], "vertex_ai_project": "second"}"#)]
#[case::empty_object(r#"{"vertex_project": {}, "vertex_ai_project": "second"}"#)]
fn a_falsy_alias_falls_through_to_the_second_name(#[case] source: &str) {
    let resolution = resolved(source);
    assert_eq!(resolution.project.as_deref(), Some("second"));
    assert!(!resolution.optional_params.contains_key("vertex_project"));
    assert!(!resolution.optional_params.contains_key("vertex_ai_project"));
}

#[test]
fn the_configured_values_are_the_last_fallback() {
    let case = Case::new("gemini-1.5-pro");
    let resolution = case.resolve(&configured());
    assert_eq!(resolution.project.as_deref(), Some("settings-project"));
    assert_eq!(resolution.location.as_deref(), Some("settings-location"));
    assert_eq!(
        resolution
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("settings-creds")
    );
}

#[test]
fn a_wrong_typed_alias_names_its_field() {
    assert_eq!(
        rejected(r#"{"vertex_project": 5}"#),
        "the vertex_project option must be a string"
    );
    assert_eq!(
        rejected(r#"{"vertex_location": ["x"]}"#),
        "the vertex_location option must be a string"
    );
}

#[test]
fn a_zero_alias_is_falsy_before_its_type_is_read() {
    let resolution = resolved(r#"{"vertex_project": 0}"#);
    assert_eq!(resolution.project.as_deref(), Some("settings-project"));
    assert!(resolution.optional_params.is_empty());
}

#[rstest]
#[case::null("null", false)]
#[case::false_bool("false", false)]
#[case::zero_number("0", false)]
#[case::zero_float("0.0", false)]
#[case::empty_string(r#""""#, false)]
#[case::empty_list("[]", false)]
#[case::empty_object("{}", false)]
#[case::true_bool("true", true)]
#[case::one_number("1", true)]
#[case::filled_list("[null]", true)]
#[case::filled_object(r#"{"a": null}"#, true)]
fn python_truthiness_decides_the_chains(#[case] source: &str, #[case] expected: bool) {
    let value: Json = serde_json::from_str(source).expect("a JSON value");
    assert_eq!(keeps(&value), expected);
}

#[test]
fn the_blank_string_is_truthy() {
    let value: Json = serde_json::from_str(r#"" ""#).expect("a JSON value");
    assert!(keeps(&value));
    let resolution = resolved(r#"{"vertex_project": " ", "vertex_ai_project": "second"}"#);
    assert_eq!(resolution.project.as_deref(), Some(" "));
    assert_eq!(
        resolution.optional_params.get("vertex_ai_project"),
        Some(&text("second"))
    );
}

#[test]
fn an_explicit_api_base_wins() {
    let mut case = Case::new("gemini-1.5-pro");
    case.api_base = Some("https://explicit.example".to_owned());
    case.pinned = pinned(r#"{"api_base": "https://pinned.example"}"#);
    let resolution = case.resolve(&configured());
    assert_eq!(
        resolution.api_base.as_deref(),
        Some("https://explicit.example")
    );
}

#[test]
fn the_pinned_base_sits_between_the_request_and_the_settings() {
    let mut case = Case::new("gemini-1.5-pro");
    case.pinned = pinned(r#"{"api_base": "https://pinned.example"}"#);
    let resolution = case.resolve(&configured());
    assert_eq!(
        resolution.api_base.as_deref(),
        Some("https://pinned.example")
    );
}

#[test]
fn the_settings_generic_base_follows_the_pin() {
    let case = Case::new("gemini-1.5-pro");
    let resolution = case.resolve(&configured());
    assert_eq!(
        resolution.api_base.as_deref(),
        Some("https://settings.example")
    );
}

#[test]
fn an_empty_configured_fallback_base_reads_as_unset() {
    let settings = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: Some(String::new()),
        gemini_api_base: Some(String::new()),
        generic_api_key: None,
        environment_key: None,
        palm_api_key: None,
    };
    let case = Case::new("gemini-1.5-pro");
    assert!(case.resolve(&settings).api_base.is_none());
    let mut beta = Case::new("gemini-1.5-pro");
    beta.entry = Entry::Beta;
    assert!(beta.resolve(&settings).api_base.is_none());
}

#[test]
fn normal_falls_back_to_the_vertex_base() {
    let settings = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: Some("https://vertex-env.example".to_owned()),
        gemini_api_base: Some("https://gemini-env.example".to_owned()),
        generic_api_key: None,
        environment_key: None,
        palm_api_key: None,
    };
    let case = Case::new("gemini-1.5-pro");
    let resolution = case.resolve(&settings);
    assert_eq!(
        resolution.api_base.as_deref(),
        Some("https://vertex-env.example")
    );
}

#[test]
fn beta_falls_back_to_the_gemini_base() {
    let settings = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: Some("https://vertex-env.example".to_owned()),
        gemini_api_base: Some("https://gemini-env.example".to_owned()),
        generic_api_key: None,
        environment_key: None,
        palm_api_key: None,
    };
    let mut case = Case::new("gemini-1.5-pro");
    case.entry = Entry::Beta;
    let resolution = case.resolve(&settings);
    assert_eq!(
        resolution.api_base.as_deref(),
        Some("https://gemini-env.example")
    );
}

#[test]
fn normal_never_reads_the_gemini_base() {
    let settings = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: None,
        gemini_api_base: Some("https://gemini-env.example".to_owned()),
        generic_api_key: None,
        environment_key: None,
        palm_api_key: None,
    };
    let case = Case::new("gemini-1.5-pro");
    assert!(case.resolve(&settings).api_base.is_none());
}

#[test]
fn an_empty_base_reads_as_unset() {
    let mut case = Case::new("gemini-1.5-pro");
    case.api_base = Some(String::new());
    case.pinned = pinned(r#"{"api_base": ""}"#);
    assert!(
        case.resolve(&VertexDispatchSettings::default())
            .api_base
            .is_none()
    );

    let mut pinned_file = Case::new("gemini-1.5-pro");
    pinned_file.pinned = pinned(r#"{"api_base": ""}"#);
    let resolution = pinned_file.resolve(&configured());
    assert_eq!(
        resolution.api_base.as_deref(),
        Some("https://settings.example")
    );
}

#[test]
fn beta_reads_the_key_chain_in_order() {
    let mut with_explicit = Case::new("gemini-1.5-pro");
    with_explicit.entry = Entry::Beta;
    with_explicit.api_key = Some(SecretString::from("explicit-key"));
    let explicit = with_explicit.resolve(&configured());
    assert_eq!(
        explicit.api_key.as_ref().map(|key| key.expose_secret()),
        Some("explicit-key")
    );

    let mut without_explicit = Case::new("gemini-1.5-pro");
    without_explicit.entry = Entry::Beta;
    let chained = without_explicit.resolve(&configured());
    assert_eq!(
        chained.api_key.as_ref().map(|key| key.expose_secret()),
        Some("environment-key")
    );
}

#[test]
fn beta_falls_back_to_the_palm_and_then_the_module_key() {
    let palm_only = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: None,
        gemini_api_base: None,
        generic_api_key: Some(SecretString::from("settings-key")),
        environment_key: None,
        palm_api_key: Some(SecretString::from("palm-key")),
    };
    let mut case = Case::new("gemini-1.5-pro");
    case.entry = Entry::Beta;
    assert_eq!(
        case.resolve(&palm_only)
            .api_key
            .as_ref()
            .map(|key| key.expose_secret()),
        Some("palm-key")
    );

    let module_only = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: None,
        gemini_api_base: None,
        generic_api_key: Some(SecretString::from("settings-key")),
        environment_key: None,
        palm_api_key: None,
    };
    assert_eq!(
        case.resolve(&module_only)
            .api_key
            .as_ref()
            .map(|key| key.expose_secret()),
        Some("settings-key")
    );
}

#[test]
fn beta_skips_an_empty_key_in_the_chain() {
    let settings = VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: None,
        gemini_api_base: None,
        generic_api_key: None,
        environment_key: Some(SecretString::from("")),
        palm_api_key: Some(SecretString::from("palm-key")),
    };
    let mut case = Case::new("gemini-1.5-pro");
    case.entry = Entry::Beta;
    case.api_key = Some(SecretString::from(""));
    assert_eq!(
        case.resolve(&settings)
            .api_key
            .as_ref()
            .map(|key| key.expose_secret()),
        Some("palm-key")
    );
}

#[test]
fn normal_never_reads_a_key() {
    let mut case = Case::new("gemini-1.5-pro");
    case.api_key = Some(SecretString::from("explicit-key"));
    assert!(case.resolve(&configured()).api_key.is_none());
}

#[test]
fn a_gemini_base_model_overrides_the_name_route() {
    let mut case = Case::new("claude-3-5-sonnet");
    case.litellm_params = params(r#"{"base_model": "gemini-2.0-flash"}"#);
    assert_eq!(case.resolve(&configured()).route, Route::Gemini);
}

#[test]
fn a_base_model_without_gemini_does_not_override() {
    let mut case = Case::new("text-bison");
    case.litellm_params = params(r#"{"base_model": "llama3-70b"}"#);
    assert_eq!(case.resolve(&configured()).route, Route::Legacy);

    let mut nulled = Case::new("gemini-2.0-flash");
    nulled.litellm_params = params(r#"{"base_model": null}"#);
    assert_eq!(nulled.resolve(&configured()).route, Route::Gemini);
}

#[test]
fn a_non_text_base_model_names_its_field() {
    let mut case = Case::new("text-bison");
    case.litellm_params = params(r#"{"base_model": 5}"#);
    assert_eq!(
        case.reject(&configured()).to_string(),
        "the base_model option must be a string"
    );
}

#[test]
fn agent_engine_names_route_before_the_model_names() {
    let case = Case::new("agent_engine/1234567890");
    assert_eq!(case.resolve(&configured()).route, Route::AgentEngine);
}

#[test]
fn numeric_endpoint_ids_with_a_base_take_the_gemini_path() {
    let mut case = Case::new("1234567890");
    case.litellm_params = params(r#"{"api_base": "http://10.96.32.8"}"#);
    assert_eq!(case.resolve(&configured()).route, Route::Gemini);
}

#[test]
fn numeric_models_without_a_base_stay_legacy() {
    let case = Case::new("1234567890");
    assert_eq!(case.resolve(&configured()).route, Route::Legacy);

    let mut falsy = Case::new("1234567890");
    falsy.litellm_params = params(r#"{"api_base": ""}"#);
    assert_eq!(falsy.resolve(&configured()).route, Route::Legacy);
}

#[test]
fn the_partner_prefixes_are_litellms_list() {
    assert_eq!(
        PARTNER_PREFIXES,
        [
            "meta/",
            "deepseek-ai",
            "mistral",
            "codestral",
            "jamba",
            "claude",
            "qwen",
            "openai/gpt-oss-",
            "minimaxai/",
            "moonshotai/",
            "zai-org/",
            "google/gemma-",
        ]
    );
}

#[rstest]
#[case::meta("meta/")]
#[case::deepseek("deepseek-ai")]
#[case::mistral("mistral")]
#[case::codestral("codestral")]
#[case::jamba("jamba")]
#[case::claude("claude")]
#[case::qwen("qwen")]
#[case::gpt_oss("openai/gpt-oss-")]
#[case::minimax("minimaxai/")]
#[case::moonshot("moonshotai/")]
#[case::zai("zai-org/")]
#[case::google_gemma("google/gemma-")]
fn every_partner_prefix_routes_to_partner(#[case] prefix: &str) {
    let case = Case::new(&format!("{prefix}model"));
    assert_eq!(case.resolve(&configured()).route, Route::Partner);
}

#[test]
fn gemma_paths_route_to_gemma_but_google_gemma_to_partner() {
    let path = Case::new("gemma/gemma-3-12b-it");
    assert_eq!(path.resolve(&configured()).route, Route::Gemma);
    let maas = Case::new("google/gemma-3-27b-it");
    assert_eq!(maas.resolve(&configured()).route, Route::Partner);
}

#[test]
fn bge_names_route_to_the_legacy_handler() {
    let path = Case::new("bge/multilingual-e5");
    assert_eq!(path.resolve(&configured()).route, Route::Legacy);
    let mixed = Case::new("BGE-large");
    assert_eq!(mixed.resolve(&configured()).route, Route::Legacy);
}

// the case-insensitive match alone sends a gemini-named model to the legacy handler
#[test]
fn a_case_insensitive_bge_name_alone_routes_to_the_legacy_handler() {
    let mixed = Case::new("gemini-bge");
    assert_eq!(mixed.resolve(&configured()).route, Route::Legacy);
}

#[rstest]
#[case::xai("xai/grok-4.1-fast")]
#[case::openai_maas("openai/whisper-large-v3")]
fn model_garden_names_route_to_the_garden(#[case] model: &str) {
    let case = Case::new(model);
    assert_eq!(case.resolve(&configured()).route, Route::ModelGarden);
}

#[rstest]
#[case::gemini("gemini-2.0-flash", Route::Gemini)]
#[case::text_bison("text-bison", Route::Legacy)]
#[case::chat_bison("chat-bison@002", Route::Legacy)]
fn gemini_names_and_the_rest_route_by_name(#[case] model: &str, #[case] route: Route) {
    let case = Case::new(model);
    assert_eq!(case.resolve(&configured()).route, route);
}

#[test]
fn beta_always_takes_the_gemini_route() {
    let mut case = Case::new("agent_engine/1234567890");
    case.entry = Entry::Beta;
    assert_eq!(case.resolve(&configured()).route, Route::Gemini);
    assert_eq!(case.resolve(&configured()).entry, Entry::Beta);
}

#[test]
fn agent_engine_writes_the_resolved_values() {
    let mut case = Case::new("agent_engine/project/location/id");
    case.optional_params = params(
        r#"{"vertex_project": "project", "vertex_location": "location", "vertex_credentials": "creds"}"#,
    );
    let resolution = case.resolve(&VertexDispatchSettings::default());
    assert_eq!(
        resolution.litellm_params.get("vertex_project"),
        Some(&text("project"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_location"),
        Some(&text("location"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_credentials"),
        Some(&text("creds"))
    );
    // the aliases are still the entry's pops, so the handler's options do not carry them
    assert!(resolution.optional_params.is_empty());
}

#[test]
fn agent_engine_writes_nulls_for_absent_values() {
    let case = Case::new("agent_engine/project/location/id");
    let resolution = case.resolve(&VertexDispatchSettings::default());
    assert_eq!(
        resolution.litellm_params.get("vertex_project"),
        Some(&Json::Null)
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_location"),
        Some(&Json::Null)
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_credentials"),
        Some(&Json::Null)
    );
}

#[test]
fn agent_engine_keeps_other_litellm_params() {
    let mut case = Case::new("agent_engine/project/location/id");
    case.litellm_params = params(r#"{"custom_llm_provider": "vertex_ai", "stream": true}"#);
    let resolution = case.resolve(&configured());
    assert_eq!(
        resolution.litellm_params.get("custom_llm_provider"),
        Some(&text("vertex_ai"))
    );
    assert_eq!(
        resolution.litellm_params.get("stream"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_project"),
        Some(&text("settings-project"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_credentials"),
        Some(&text("settings-creds"))
    );
}

#[test]
fn other_routes_leave_litellm_params_alone() {
    let mut case = Case::new("gemini-1.5-pro");
    case.litellm_params = params(r#"{"custom_llm_provider": "vertex_ai"}"#);
    let resolution = case.resolve(&configured());
    assert_eq!(resolution.litellm_params.len(), 1);
    assert_eq!(
        resolution.litellm_params.get("custom_llm_provider"),
        Some(&text("vertex_ai"))
    );
}

#[rstest]
#[case::stream_false(r#"{"stream": false}"#, false)]
#[case::stream_string(r#"{"stream": "true"}"#, false)]
#[case::stream_number(r#"{"stream": 1}"#, false)]
#[case::stream_true(r#"{"stream": true}"#, true)]
fn a_literal_true_stream_wraps_a_legacy_answer(#[case] options: &str, #[case] wrapped: bool) {
    let mut case = Case::new("text-bison");
    case.optional_params = params(options);
    assert_eq!(case.resolve(&configured()).legacy_stream, wrapped);
}

#[test]
fn the_legacy_wrap_needs_a_synchronous_call() {
    let mut case = Case::new("text-bison");
    case.optional_params = params(r#"{"stream": true}"#);
    case.acompletion = true;
    assert!(!case.resolve(&configured()).legacy_stream);
}

#[test]
fn a_stream_outside_the_legacy_route_is_not_wrapped() {
    let mut case = Case::new("gemini-1.5-pro");
    case.optional_params = params(r#"{"stream": true}"#);
    assert!(!case.resolve(&configured()).legacy_stream);
}

#[test]
fn pinned_options_sit_between_the_request_and_the_settings() {
    let mut pinned_only = Case::new("gemini-1.5-pro");
    pinned_only.pinned = pinned(&format!(
        r#"{{"vertex_ai_project": "pinned-project", "vertex_location": "pinned-location", "vertex_credentials": {ACCOUNT}}}"#
    ));
    let resolution = pinned_only.resolve(&configured());
    assert_eq!(resolution.project.as_deref(), Some("pinned-project"));
    assert_eq!(resolution.location.as_deref(), Some("pinned-location"));
    assert!(matches!(
        resolution.credentials,
        Some(ConfiguredCredentials::Source(_))
    ));
    assert!(resolution.optional_params.is_empty());

    let mut overridden = Case::new("gemini-1.5-pro");
    overridden.pinned = pinned(r#"{"vertex_project": "pinned-project"}"#);
    overridden.optional_params = params(r#"{"vertex_project": "option-project"}"#);
    let overridden_resolution = overridden.resolve(&configured());
    assert_eq!(
        overridden_resolution.project.as_deref(),
        Some("option-project")
    );
}

// LiteLLM's router calls completion(**{**deployment_params, **client_kwargs}), and main.py pops that one dict
#[test]
fn a_pinned_first_alias_beats_a_client_second_alias() {
    let mut case = Case::new("gemini-1.5-pro");
    case.pinned =
        pinned(r#"{"vertex_project": "pinned-project", "vertex_location": "pinned-location"}"#);
    case.optional_params = params(
        r#"{"vertex_ai_project": "client-project", "vertex_ai_location": "client-location"}"#,
    );
    let resolution = case.resolve(&configured());
    assert_eq!(resolution.project.as_deref(), Some("pinned-project"));
    assert_eq!(resolution.location.as_deref(), Some("pinned-location"));
    assert_eq!(
        resolution.optional_params.get("vertex_ai_project"),
        Some(&text("client-project"))
    );
    assert_eq!(
        resolution.optional_params.get("vertex_ai_location"),
        Some(&text("client-location"))
    );
}

#[test]
fn a_client_value_replaces_the_pin_under_the_same_name() {
    let mut replaced = Case::new("gemini-1.5-pro");
    replaced.pinned = pinned(r#"{"vertex_project": "pinned-project"}"#);
    replaced.optional_params = params(r#"{"vertex_project": "client-project"}"#);
    let resolution = replaced.resolve(&configured());
    assert_eq!(resolution.project.as_deref(), Some("client-project"));

    let mut nulled = Case::new("gemini-1.5-pro");
    nulled.pinned =
        pinned(r#"{"vertex_project": "pinned-project", "vertex_ai_project": "pinned-second"}"#);
    nulled.optional_params = params(r#"{"vertex_project": null}"#);
    let nulled_resolution = nulled.resolve(&VertexDispatchSettings::default());
    assert_eq!(nulled_resolution.project.as_deref(), Some("pinned-second"));
}

#[rstest]
#[case::first_pin_wins(
    r#"{"vertex_credentials": "first", "vertex_ai_credentials": "second"}"#,
    "{}",
    Some("first")
)]
#[case::second_pin_alone(r#"{"vertex_ai_credentials": "second"}"#, "{}", Some("second"))]
#[case::client_null_skips_the_first_pin(
    r#"{"vertex_credentials": "first", "vertex_ai_credentials": "second"}"#,
    r#"{"vertex_credentials": null}"#,
    Some("second")
)]
#[case::client_first_beats_the_pin(
    r#"{"vertex_credentials": "first"}"#,
    r#"{"vertex_credentials": "client"}"#,
    Some("client")
)]
#[case::pinned_first_beats_client_second(
    r#"{"vertex_credentials": "first"}"#,
    r#"{"vertex_ai_credentials": "client"}"#,
    Some("first")
)]
#[case::no_pin("{}", "{}", None)]
fn pinned_credentials_follow_the_merged_alias_order(
    #[case] pins: &str,
    #[case] options: &str,
    #[case] expected: Option<&str>,
) {
    let mut case = Case::new("gemini-1.5-pro");
    case.pinned = pinned(pins);
    case.optional_params = params(options);
    assert_eq!(
        case.resolve(&VertexDispatchSettings::default())
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        expected
    );
}

#[test]
fn an_empty_pinned_credential_reads_as_absent() {
    let mut case = Case::new("gemini-1.5-pro");
    case.pinned = pinned(r#"{"vertex_credentials": ""}"#);
    assert!(
        case.resolve(&VertexDispatchSettings::default())
            .credentials
            .is_none()
    );
    let resolution = case.resolve(&configured());
    assert_eq!(
        resolution
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("settings-creds")
    );
}

#[test]
fn an_empty_credential_option_falls_through() {
    let resolution = resolved(r#"{"vertex_credentials": ""}"#);
    assert_eq!(
        resolution
            .credentials
            .as_ref()
            .and_then(ConfiguredCredentials::as_text),
        Some("settings-creds")
    );
}

#[rstest]
#[case::vertex_credentials("vertex_credentials")]
#[case::vertex_ai_credentials("vertex_ai_credentials")]
fn an_object_credential_decodes_to_a_source(#[case] alias: &str) {
    let resolution = resolved(&format!(r#"{{"{alias}": {ACCOUNT}}}"#));
    let Some(ConfiguredCredentials::Source(CredentialSource::ServiceAccount(account))) =
        resolution.credentials
    else {
        panic!("an inline service-account object decodes to a credential source");
    };
    assert_eq!(account.client_email, "sa@example.iam");
    assert_eq!(account.project_id.as_deref(), Some("object-project"));
}

#[rstest]
#[case::boolean("true")]
#[case::number("5")]
#[case::list(r#"["a"]"#)]
fn a_credential_of_another_type_names_its_field(#[case] value: &str) {
    assert_eq!(
        rejected(&format!(r#"{{"vertex_credentials": {value}}}"#)),
        "the vertex_credentials option must be a string or an object"
    );
}

#[test]
fn an_unreadable_credential_names_its_field() {
    assert_eq!(
        rejected(r#"{"vertex_ai_credentials": {"type": "service_account"}}"#),
        "the vertex_ai_credentials option is not a readable credential"
    );
}
