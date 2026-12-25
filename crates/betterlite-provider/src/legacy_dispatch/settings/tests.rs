#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::proxy_custom_dispatch::Settings as DispatchSettings;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use http::header::AUTHORIZATION;
use rstest::rstest;
use secrecy::SecretString;
use url::Url;

use super::{LegacyInputs, LegacySettings};
use crate::legacy_dispatch::{aleph, custom};
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;

// what ChatDeployment::resolve_with fills an absent base with
const OPENAI_BASE: &str = "https://api.openai.com/v1";
const CUSTOM_BASE: &str = "http://10.0.0.1:8080/generate";
const GLOBAL_ALEPH_BASE: &str = "https://global.example/complete";

fn deployment(api_base: &str, legacy: LegacyInputs) -> Deployment {
    Deployment {
        model: String::from("legacy-model"),
        api_base: String::from(api_base),
        endpoint: Url::parse(api_base).unwrap(),
        api_key: Some(SecretString::from(String::from("own-key"))),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        legacy: Some(legacy),
    }
}

// ALEPH_ALPHA_API_BASE is always set; ALEPH_ALPHA_API_KEY, litellm.api_base and litellm.api_key vary per case
fn settings(
    environment_key: Option<&str>,
    global_base: Option<&str>,
    global_key: Option<&str>,
) -> LegacySettings {
    LegacySettings {
        dispatch: DispatchSettings {
            aleph_alpha_key: None,
            aleph_alpha_api_key: environment_key.map(|key| SecretString::from(key.to_owned())),
            alephalpha_api_key: None,
            aleph_alpha_api_base: Some(String::from("https://aleph.example/complete")),
        },
        api_base: global_base.map(str::to_owned),
        api_key: global_key.map(|key| SecretString::from(key.to_owned())),
    }
}

fn inputs(values: LegacySettings, configured: bool) -> LegacyInputs {
    LegacyInputs {
        settings: Arc::new(values),
        base_configured: configured,
        key_configured: configured,
    }
}

fn chat() -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("client-alias"),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}]}"#).unwrap(),
        control: ControlOptions::default(),
    }))
}

#[rstest]
#[case::past_the_openai_fallbacks(
    settings(Some("env-key"), None, None),
    OPENAI_BASE,
    false,
    "https://aleph.example/complete",
    "Bearer env-key"
)]
#[case::litellm_base_first_and_key_last(
    settings(None, Some(GLOBAL_ALEPH_BASE), Some("global-key")),
    OPENAI_BASE,
    false,
    GLOBAL_ALEPH_BASE,
    "Bearer global-key"
)]
#[case::the_deployments_own_values(
    settings(Some("env-key"), Some(GLOBAL_ALEPH_BASE), Some("global-key")),
    "https://own.example/complete",
    true,
    "https://own.example/complete",
    "Bearer own-key"
)]
fn seam_aleph_takes_main_py_chains(
    #[case] legacy: LegacySettings,
    #[case] api_base: &str,
    #[case] configured: bool,
    #[case] url: &str,
    #[case] bearer: &str,
) {
    let deployment = deployment(api_base, inputs(legacy, configured));
    let call = aleph::prepare(&chat(), &deployment).unwrap();
    assert_eq!(call.request.url.as_str(), url);
    let authorization = call.request.headers.get(AUTHORIZATION).unwrap();
    assert_eq!(authorization.to_str().unwrap(), bearer);
}

#[rstest]
#[case::litellm_api_base_first(
    Some("http://global.example/generate"),
    "http://global.example/generate"
)]
#[case::the_deployments_own_base(None, CUSTOM_BASE)]
fn seam_custom_puts_litellm_api_base_first(#[case] global: Option<&str>, #[case] url: &str) {
    let deployment = deployment(CUSTOM_BASE, inputs(settings(None, global, None), true));
    let call = custom::prepare(&chat(), &deployment).unwrap();
    assert_eq!(call.url.as_str(), url);
}

#[test]
fn seam_custom_without_any_base_fails_with_litellms_value_error() {
    let deployment = deployment(OPENAI_BASE, inputs(settings(None, None, None), false));
    let refused = custom::prepare(&chat(), &deployment).unwrap_err();
    let OperationError::Decode { source, .. } = refused else {
        panic!("a custom deployment without a base fails before any request");
    };
    assert_eq!(
        source.to_string(),
        "api_base not set. Set api_base or litellm.api_base for custom endpoints"
    );
}
