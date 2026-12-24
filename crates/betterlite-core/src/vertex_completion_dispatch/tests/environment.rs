#![cfg(test)]

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::vertex::{GeminiThinkingSettings, VertexDispatchSettings};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

use super::{Case, credentials, params, pinned, text};
use crate::vertex_completion_dispatch::environment::{
    EnvironmentLink, VertexEnvironment, environment_reads,
};
use crate::vertex_completion_dispatch::{Entry, Route, VertexCompletionDispatchError};

const NORMAL_READS: [EnvironmentLink; 4] = [
    EnvironmentLink::Project,
    EnvironmentLink::Location,
    EnvironmentLink::Credentials,
    EnvironmentLink::ApiBase,
];

const BETA_READS: [EnvironmentLink; 5] = [
    EnvironmentLink::Project,
    EnvironmentLink::Location,
    EnvironmentLink::Credentials,
    EnvironmentLink::ApiKey,
    EnvironmentLink::ApiBase,
];

// the litellm tier each chain reads before its get_secret name
fn litellm_tier(
    project: Option<&str>,
    location: Option<&str>,
    api_base: Option<&str>,
    api_key: Option<&str>,
) -> VertexDispatchSettings {
    VertexDispatchSettings {
        project: project.map(str::to_owned),
        location: location.map(str::to_owned),
        generic_api_base: api_base.map(str::to_owned),
        gemini_api_base: None,
        generic_api_key: api_key.map(SecretString::from),
        environment_key: None,
        thinking: GeminiThinkingSettings::default(),
    }
}

#[rstest]
#[case::normal(Entry::Normal, NORMAL_READS.as_slice())]
#[case::beta(Entry::Beta, BETA_READS.as_slice())]
fn environment_unset_chains_read_every_link_in_order(
    #[case] entry: Entry,
    #[case] expected: &[EnvironmentLink],
) {
    let mut case = Case::new("gemini-2.5-flash");
    case.entry = entry;
    let reads = environment_reads(case.request(), &VertexDispatchSettings::default())
        .expect("the request selects");
    assert_eq!(reads.links, expected);
}

// each earlier tier stops its own get_secret read; the beta entry shows every link at once
#[rstest]
#[case::pinned_project(
    "{}",
    r#"{"vertex_project": "pinned"}"#,
    None,
    None,
    EnvironmentLink::Project
)]
#[case::second_project_option(
    r#"{"vertex_ai_project": "option"}"#,
    "{}",
    None,
    None,
    EnvironmentLink::Project
)]
#[case::location_option(
    r#"{"vertex_location": "option"}"#,
    "{}",
    None,
    None,
    EnvironmentLink::Location
)]
#[case::credentials_option(
    r#"{"vertex_credentials": "option-creds"}"#,
    "{}",
    None,
    None,
    EnvironmentLink::Credentials
)]
#[case::pinned_credentials(
    "{}",
    r#"{"vertex_credentials": "pinned-creds"}"#,
    None,
    None,
    EnvironmentLink::Credentials
)]
#[case::request_base(
    "{}",
    "{}",
    Some("https://request.example"),
    None,
    EnvironmentLink::ApiBase
)]
#[case::pinned_base(
    "{}",
    r#"{"api_base": "https://pinned.example"}"#,
    None,
    None,
    EnvironmentLink::ApiBase
)]
#[case::call_key("{}", "{}", None, Some("call-key"), EnvironmentLink::ApiKey)]
fn environment_an_earlier_tier_clears_its_link(
    #[case] options: &str,
    #[case] pins: &str,
    #[case] api_base: Option<&str>,
    #[case] api_key: Option<&str>,
    #[case] cleared: EnvironmentLink,
) {
    let mut case = Case::new("gemini-2.5-flash");
    case.entry = Entry::Beta;
    case.optional_params = params(options);
    case.pinned = pinned(pins);
    case.api_base = api_base.map(str::to_owned);
    case.api_key = api_key.map(SecretString::from);
    let reads = environment_reads(case.request(), &VertexDispatchSettings::default())
        .expect("the request selects");
    let expected: Vec<EnvironmentLink> = BETA_READS
        .into_iter()
        .filter(|link| *link != cleared)
        .collect();
    assert_eq!(reads.links, expected);
}

// litellm.vertex_project, litellm.vertex_location and litellm.api_base come before their names
#[rstest]
#[case::settings_project(Some("settings-project"), None, None, EnvironmentLink::Project)]
#[case::settings_location(None, Some("settings-location"), None, EnvironmentLink::Location)]
#[case::settings_base(None, None, Some("https://settings.example"), EnvironmentLink::ApiBase)]
fn environment_a_litellm_setting_clears_its_link(
    #[case] project: Option<&str>,
    #[case] location: Option<&str>,
    #[case] api_base: Option<&str>,
    #[case] cleared: EnvironmentLink,
) {
    let settings = litellm_tier(project, location, api_base, None);
    let case = Case::new("gemini-2.5-flash");
    let reads = environment_reads(case.request(), &settings).expect("the request selects");
    let expected: Vec<EnvironmentLink> = NORMAL_READS
        .into_iter()
        .filter(|link| *link != cleared)
        .collect();
    assert_eq!(reads.links, expected);
}

// litellm.api_key follows GOOGLE_API_KEY, GEMINI_API_KEY and PALM_API_KEY, and an empty call key is no key
#[rstest]
#[case::module_key(None)]
#[case::empty_call_key(Some(""))]
fn environment_only_the_call_key_stops_the_key_reads(#[case] api_key: Option<&str>) {
    let settings = litellm_tier(None, None, None, Some("settings-key"));
    let mut case = Case::new("gemini-2.5-flash");
    case.entry = Entry::Beta;
    case.api_key = api_key.map(SecretString::from);
    let reads = environment_reads(case.request(), &settings).expect("the request selects");
    assert_eq!(reads.links, BETA_READS);
}

// a wrong-typed option fails the call before any secret is read, as select answers it
#[test]
fn environment_reads_answer_an_option_error_first() {
    let mut case = Case::new("gemini-2.5-flash");
    case.optional_params = params(r#"{"vertex_project": 5}"#);
    let error = environment_reads(case.request(), &VertexDispatchSettings::default())
        .expect_err("the option is rejected");
    assert!(matches!(
        error,
        VertexCompletionDispatchError::TextOption { field } if field == "vertex_project"
    ));
}

#[test]
fn environment_select_takes_the_option_then_the_setting_then_the_answer() {
    let mut case = Case::new("gemini-2.5-flash");
    case.environment.project = Some(String::from("environment-project"));
    case.environment.location = Some(String::from("environment-location"));
    let answered = case.resolve(&VertexDispatchSettings::default()).project;
    assert_eq!(answered.as_deref(), Some("environment-project"));
    let settings = litellm_tier(Some("settings-project"), None, None, None);
    let configured = case.resolve(&settings);
    assert_eq!(configured.project.as_deref(), Some("settings-project"));
    assert_eq!(configured.location.as_deref(), Some("environment-location"));
    case.optional_params = params(r#"{"vertex_project": "option-project"}"#);
    let given = case.resolve(&settings);
    assert_eq!(given.project.as_deref(), Some("option-project"));
}

#[test]
fn environment_select_takes_the_beta_key_in_order() {
    let settings = litellm_tier(None, None, None, Some("settings-key"));
    let mut case = Case::new("gemini-2.5-flash");
    case.entry = Entry::Beta;
    let module = case.resolve(&settings);
    assert_eq!(
        module.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("settings-key")
    );
    case.environment.api_key = Some(SecretString::from("environment-key"));
    let environment = case.resolve(&settings);
    assert_eq!(
        environment
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("environment-key")
    );
    case.api_key = Some(SecretString::from("call-key"));
    let call = case.resolve(&settings);
    assert_eq!(
        call.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("call-key")
    );
}

// Agent Engine reads the resolved values from litellm_params, so a read answer reaches its handler there
#[test]
fn environment_agent_engine_writes_the_read_values() {
    let mut case = Case::new("agent_engine/project/location/id");
    case.route = Route::AgentEngine;
    case.environment.project = Some(String::from("environment-project"));
    case.environment.location = Some(String::from("environment-location"));
    case.environment.credentials = Some(credentials("environment-creds"));
    let resolution = case.resolve(&VertexDispatchSettings::default());
    assert_eq!(
        resolution.litellm_params.get("vertex_project"),
        Some(&text("environment-project"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_location"),
        Some(&text("environment-location"))
    );
    assert_eq!(
        resolution.litellm_params.get("vertex_credentials"),
        Some(&text("environment-creds"))
    );
    assert!(matches!(
        resolution.credentials,
        Some(ConfiguredCredentials::Text(_))
    ));
}
