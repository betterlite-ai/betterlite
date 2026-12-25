#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use url::Url;

use crate::prepared::body::headers::{
    HostedAuth, compatible_headers, openai_headers, sdk_accept, sdk_headers_from_entries,
    validated_wire_headers, wire_headers,
};
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

fn deployment() -> Deployment {
    Deployment {
        model: String::from("g"),
        api_base: String::from("http://127.0.0.1:9/v1"),
        endpoint: Url::parse("http://127.0.0.1:9/v1/chat/completions").unwrap(),
        api_key: Some(SecretString::from(String::from("deployment-key"))),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
    }
}

fn regional_runtime(experimental: bool) -> Arc<RegionalRuntime> {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a policy");
    let client = ProxiedClient::outbound(&Arc::new(proxy)).expect("a client");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("a config");
    let mut built = RegionalRuntime::new(
        &config,
        &client,
        Arc::new(ModelCatalog::default()),
        Arc::new(config.sections.user_url_policy.clone()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .expect("runtime");
    built.hosted.experimental_handler = experimental;
    Arc::new(built)
}

fn experimental_deployment() -> Deployment {
    let mut entry = deployment();
    entry.regional = Some(regional_runtime(true));
    entry
}

fn parse_request(body: &[u8]) -> ChatRequest {
    ChatRequest::parse(body).expect("a chat request")
}

#[test]
fn sdk_defaults_accept_json_on_a_buffered_call() {
    let defaults = sdk_headers_from_entries(None, &IndexMap::new()).unwrap();
    assert_eq!(defaults.get(ACCEPT).unwrap(), "application/json");
    let entries = IndexMap::from([(String::from("Accept"), String::from("text/plain"))]);
    let replaced = sdk_headers_from_entries(None, &entries).unwrap();
    let values: Vec<_> = replaced
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, ["text/plain"]);
}

#[rstest]
#[case::keyed_plain(true, false)]
#[case::keyed_extra(true, true)]
#[case::anonymous_plain(false, false)]
#[case::anonymous_extra(false, true)]
fn sdk_headers_accept_json_on_every_call(#[case] keyed: bool, #[case] caller_header: bool) {
    let key = keyed.then(|| SecretString::from(String::from("deployment-key")));
    let mut entries = IndexMap::new();
    if caller_header {
        entries.insert(String::from("x-trace"), String::from("visible"));
    }
    let sdk = sdk_headers_from_entries(key.as_ref(), &entries).unwrap();
    assert_eq!(sdk.get(ACCEPT).unwrap(), "application/json");
    let compatible = compatible_headers(key.as_ref(), &entries, &deployment()).unwrap();
    assert_eq!(compatible.get(ACCEPT).unwrap(), "application/json");
}

#[test]
fn openai_headers_accept_json_on_a_stream() {
    let stream = parse_request(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    );
    let headers = openai_headers(&deployment(), Some(&stream)).unwrap();
    assert_eq!(headers.get(ACCEPT).unwrap(), "application/json");
    let embedding = openai_headers(&deployment(), None).unwrap();
    assert_eq!(embedding.get(ACCEPT).unwrap(), "application/json");
    let experimental_embedding = openai_headers(&experimental_deployment(), None).unwrap();
    assert_eq!(
        experimental_embedding.get(ACCEPT).unwrap(),
        "application/json"
    );
}

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
fn experimental_headers_send_no_accept_of_their_own(#[case] streamed: bool) {
    let entry = experimental_deployment();
    let key = SecretString::from(String::from("deployment-key"));
    let body: &[u8] = if streamed {
        br#"{"model":"g","messages":[],"stream":true}"#
    } else {
        br#"{"model":"g","messages":[]}"#
    };
    let chat = parse_request(body);
    let entries = chat.supplied_header_entries().unwrap();
    let compatible = compatible_headers(Some(&key), &entries, &entry).unwrap();
    assert!(
        compatible.get(ACCEPT).is_none(),
        "compatible_headers streamed={streamed}"
    );
    assert_eq!(
        compatible.get(AUTHORIZATION).unwrap(),
        "Bearer deployment-key",
        "compatible_headers streamed={streamed}"
    );
    assert_eq!(
        compatible.get(CONTENT_TYPE).unwrap(),
        "application/json",
        "compatible_headers streamed={streamed}"
    );
    let openai = openai_headers(&entry, Some(&chat)).unwrap();
    assert!(
        openai.get(ACCEPT).is_none(),
        "openai_headers streamed={streamed}"
    );
    assert_eq!(
        openai.get(AUTHORIZATION).unwrap(),
        "Bearer deployment-key",
        "openai_headers streamed={streamed}"
    );
    assert_eq!(
        openai.get(CONTENT_TYPE).unwrap(),
        "application/json",
        "openai_headers streamed={streamed}"
    );
}

#[test]
fn a_caller_accept_replaces_the_sdk_default() {
    let chat = parse_request(
        br#"{"model":"g","messages":[],"extra_headers":{"Accept":"application/x-caller"}}"#,
    );
    let entries = chat.supplied_header_entries().unwrap();
    let key = SecretString::from(String::from("deployment-key"));
    let sdk = sdk_headers_from_entries(Some(&key), &entries).unwrap();
    let openai = openai_headers(&deployment(), Some(&chat)).unwrap();
    let compatible = compatible_headers(Some(&key), &entries, &deployment()).unwrap();
    let sdk_values: Vec<_> = sdk
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(sdk_values, ["application/x-caller"], "sdk");
    let openai_values: Vec<_> = openai
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(openai_values, ["application/x-caller"], "openai");
    let compatible_values: Vec<_> = compatible
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(compatible_values, ["application/x-caller"], "compatible");
}

#[test]
fn sdk_headers_keep_the_default_next_to_other_caller_accept_spellings() {
    let key = SecretString::from(String::from("deployment-key"));
    let lowercase = IndexMap::from([(String::from("accept"), String::from("text/plain"))]);
    let sdk = sdk_headers_from_entries(Some(&key), &lowercase).unwrap();
    let sdk_values: Vec<_> = sdk
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(sdk_values, ["application/json", "text/plain"]);
    let compatible = compatible_headers(Some(&key), &lowercase, &deployment()).unwrap();
    let compatible_values: Vec<_> = compatible
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(compatible_values, ["application/json", "text/plain"]);
}

#[rstest]
#[case::canonical("Accept", 1, "application/x-caller")]
#[case::lowercase("accept", 2, "application/json")]
#[case::uppercase("ACCEPT", 2, "application/json")]
#[case::mixed("AcCePt", 2, "application/json")]
fn sdk_accept_keeps_a_caller_accept_in_any_spelling(
    #[case] spelling: &str,
    #[case] expected_len: usize,
    #[case] expected_accept: &str,
) {
    let mut headers = Headers::new();
    headers.insert(String::from(spelling), String::from("application/x-caller"));
    sdk_accept(&mut headers, &deployment());
    assert_eq!(headers.len(), expected_len);
    assert_eq!(
        headers.get(spelling).map(String::as_str),
        Some("application/x-caller")
    );
    assert_eq!(
        headers.get("Accept").map(String::as_str),
        Some(expected_accept)
    );
}

#[test]
fn sdk_accept_writes_the_sdk_default_unless_experimental() {
    let mut headers = Headers::new();
    sdk_accept(&mut headers, &deployment());
    assert_eq!(
        headers.get("Accept").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(headers.len(), 1);
    let mut experimental = Headers::new();
    sdk_accept(&mut experimental, &experimental_deployment());
    assert!(experimental.is_empty());
    let mut caller = Headers::new();
    caller.insert(String::from("accept"), String::from("application/x-caller"));
    sdk_accept(&mut caller, &experimental_deployment());
    assert_eq!(caller.len(), 1);
    assert_eq!(
        caller.get("accept").map(String::as_str),
        Some("application/x-caller")
    );
}

#[test]
fn self_hosted_streams_send_no_accept_of_their_own() {
    let key = SecretString::from(String::from("deployment-key"));
    let entry = deployment();
    let empty: IndexMap<String, String> = IndexMap::new();
    let keyed = wire_headers(&HostedAuth::Keyed(Some(&key)), &empty, &entry).unwrap();
    assert!(keyed.get(ACCEPT).is_none());
    let raw = wire_headers(&HostedAuth::Raw, &empty, &entry).unwrap();
    assert!(raw.get(ACCEPT).is_none());
    let caller = IndexMap::from([(String::from("Accept"), String::from("application/x-caller"))]);
    let kept = wire_headers(&HostedAuth::Keyed(Some(&key)), &caller, &entry).unwrap();
    assert_eq!(kept.get(ACCEPT).unwrap(), "application/x-caller");
    let mut basic = deployment();
    basic.authorization = Some(SecretString::from(String::from("Basic dXNlcjpwYXNz")));
    let raw_basic = wire_headers(&HostedAuth::Raw, &empty, &basic).unwrap();
    assert_eq!(raw_basic.get(AUTHORIZATION).unwrap(), "Basic dXNlcjpwYXNz");
    let keyed_basic = wire_headers(&HostedAuth::Keyed(Some(&key)), &empty, &basic).unwrap();
    assert_eq!(
        keyed_basic.get(AUTHORIZATION).unwrap(),
        "Basic dXNlcjpwYXNz"
    );
    let validated = validated_wire_headers(&key, &empty).unwrap();
    assert!(validated.get(ACCEPT).is_none());
    assert_eq!(validated.get(CONTENT_TYPE).unwrap(), "application/json");
}
