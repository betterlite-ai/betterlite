#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::{answer_of, failure_of, load, openai_request, text_of};
use crate::routes::anthropic_messages::dispatch_and_routing;
use crate::routes::tests::{state_for, state_in};

const NATIVE_ADVISOR: &str = "anthropic/claude-3-haiku-20240307";
const CHAT: &str = "use_chat_completions_url_for_anthropic_messages: true";

#[rstest]
#[case::ssl_verify_env_is_false(("null", "false"), CHAT, "openai/gpt-4o", "null", false)]
#[case::file_refuses_despite_env(("false", "true"), CHAT, "openai/gpt-4o", "null", false)]
#[case::deployment_enables_tls(("true", "false"), CHAT, "openai/gpt-4o", "true", true)]
#[case::deployment_disables_tls(("true", "true"), CHAT, "openai/gpt-4o", "false", false)]
#[case::native_uses_default_tls(("true", "false"), CHAT, NATIVE_ADVISOR, "true", false)]
#[case::perplexity_responses(("true", "true"), "", "perplexity/perplexity/sonar", "false", true)]
#[case::perplexity_chat(("true", "true"), "", "perplexity/sonar", "false", false)]
#[case::network_mock(("true", "true"), "network_mock: true", "perplexity/sonar", "false", true)]
#[tokio::test]
async fn advisor_caller_api_base_tls(
    #[case] defaults: (&str, &str),
    #[case] routing: &str,
    #[case] advisor: &str,
    #[case] deployment: &str,
    #[case] accepted: bool,
) {
    let (file, env) = defaults;
    let config = load(&format!(
        "general_settings:
  allow_client_side_credentials: true
  user_url_allowed_hosts: [localhost]
litellm_settings:
  {routing}
  ssl_verify: {file}
model_list:
  - model_name: executor
    litellm_params: {{model: openai/gpt-4o-mini}}
  - model_name: advisor
    litellm_params: {{model: {advisor}, ssl_verify: {deployment}}}"
    ));
    let environment = BTreeMap::from([("SSL_VERIFY".to_owned(), env.to_owned())]);
    let state = state_in(&config, environment);
    let (dispatch, _routing) = dispatch_and_routing(&state);
    let data = openai_request(&format!(
        r#","mock_response":"accepted","tools":[{{
            "type":"advisor_20260301","model":"{advisor}",
            "api_key":"caller","api_base":"https://localhost"
        }}]"#,
    ));
    let result = dispatch.dispatch(data, None).await;
    if accepted {
        assert_eq!(text_of(&answer_of(result.unwrap())), Some("accepted"));
    } else {
        let failure = failure_of(result);
        assert_eq!(failure.error_type.as_deref(), Some("ValueError"));
        assert!(failure.message.contains("TLS verification disabled"));
    }
}

#[tokio::test]
async fn db_override_user_url_validation_advisor_dispatch() {
    // Only the chat bridge can use this deployment's TLS override.
    let config = load(
        "general_settings: {allow_client_side_credentials: true}
model_list:
  - model_name: advisor
    litellm_params: {model: openai/gpt-4o, ssl_verify: false}",
    );
    let state = state_for(&config);
    let (dispatch, _routing) = dispatch_and_routing(&state);
    let data = openai_request(
        r#","mock_response":"accepted","tools":[{
            "type":"advisor_20260301","model":"openai/gpt-4o",
            "api_key":"caller","api_base":"https://127.0.0.1"
        }]"#,
    );
    let failure = failure_of(dispatch.dispatch(data.clone(), None).await);
    assert_eq!(failure.error_type.as_deref(), Some("SSRFError"));
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_validation(false);
    let answer = dispatch.dispatch(data, None).await.unwrap();
    assert_eq!(text_of(&answer_of(answer)), Some("accepted"));
}

#[tokio::test]
async fn advisor_base_identifies_the_chat_provider_for_tls() {
    let config = load(
        "general_settings: {allow_client_side_credentials: true, user_url_validation: false}
model_list:
  - model_name: advisor
    litellm_params:
      model: not-a-known-model
      api_base: https://api.groq.com/openai/v1
      ssl_verify: false",
    );
    let state = state_for(&config);
    let (dispatch, _routing) = dispatch_and_routing(&state);
    let data = openai_request(
        r#","mock_response":"unused","tools":[{
            "type":"advisor_20260301","model":"not-a-known-model",
            "api_key":"caller","api_base":"https://api.groq.com/openai/v1"
        }]"#,
    );
    let failure = failure_of(dispatch.dispatch(data, None).await);
    assert_eq!(failure.error_type.as_deref(), Some("ValueError"));
    assert!(failure.message.contains("TLS verification disabled"));
}
