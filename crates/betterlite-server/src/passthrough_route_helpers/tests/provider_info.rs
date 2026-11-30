use std::collections::BTreeMap;

use secrecy::SecretString;

use super::super::provider_info::{
    KnownProviderConfigs, ProviderInfo, ProviderInfoLookup, UnknownProvider,
};

#[test]
fn known_provider_configs_reads_the_vllm_api_base_and_header() {
    let environment: BTreeMap<String, String> = BTreeMap::from([(
        "VLLM_API_BASE".to_owned(),
        "https://vllm.example/v1".to_owned(),
    )]);
    let configs = KnownProviderConfigs {
        environment: &environment,
    };
    let info = configs.provider_info("vllm").unwrap().unwrap();
    assert_eq!(
        info.get_api_base().as_deref(),
        Some("https://vllm.example/v1")
    );
    let headers = info.validate_environment(Some(&SecretString::from("sk-vllm")));
    assert_eq!(
        headers.get("x-api-key").map(String::as_str),
        Some("sk-vllm")
    );
    assert!(info.validate_environment(None).is_empty());
}

#[test]
fn known_provider_configs_treats_hosted_vllm_as_vllm() {
    let environment: BTreeMap<String, String> = BTreeMap::from([(
        "VLLM_API_BASE".to_owned(),
        "https://vllm.example/v1".to_owned(),
    )]);
    let configs = KnownProviderConfigs {
        environment: &environment,
    };
    let info = configs.provider_info("hosted_vllm").unwrap().unwrap();
    assert_eq!(
        info.get_api_base().as_deref(),
        Some("https://vllm.example/v1")
    );
}

#[test]
fn known_provider_configs_answers_no_vllm_api_base_without_the_environment() {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let configs = KnownProviderConfigs {
        environment: &environment,
    };
    let info = configs.provider_info("vllm").unwrap().unwrap();
    assert_eq!(info.get_api_base(), None);
}

#[test]
fn known_provider_configs_selects_a_config_without_a_ported_api_base() {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let configs = KnownProviderConfigs {
        environment: &environment,
    };
    let info = configs.provider_info("openai").unwrap().unwrap();
    assert_eq!(info.get_api_base(), None);
    assert!(info.validate_environment(None).is_empty());
}

#[test]
fn known_provider_configs_answers_a_provider_without_model_info() {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let configs = KnownProviderConfigs {
        environment: &environment,
    };
    assert!(configs.provider_info("cohere").unwrap().is_none());
}

#[test]
fn known_provider_configs_rejects_a_name_that_is_not_a_provider() {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let configs = KnownProviderConfigs {
        environment: &environment,
    };
    assert!(matches!(
        configs.provider_info("not-a-provider"),
        Err(UnknownProvider { .. })
    ));
}
