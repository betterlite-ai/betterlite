#![cfg(test)]

use betterlite_config::loader::ConfigLoader;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{NO_SETTINGS, body_of, catalog, deployment, header, http_of, server_runtime};
use crate::operation::{ChatOperation, OperationRequest};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::self_hosted_dispatch::SelfHosted;

#[test]
fn hosted_vllm_chat_sends_the_extra_headers() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let http = http_of(&prepared);
    assert_eq!(header(&http.headers, "x-body").as_deref(), Some("one"));
    assert_eq!(header(&http.headers, "x-shared").as_deref(), Some("extra"));
    assert_eq!(header(&http.headers, "x-extra").as_deref(), Some("two"));
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        Some("Bearer sk-own")
    );
    let body = body_of(&prepared);
    assert!(!body.contains_key("headers"), "{body:?}");
    assert!(!body.contains_key("extra_headers"), "{body:?}");
}

#[test]
fn lm_studio_chat_keeps_the_caller_authorization_over_the_key() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","Authorization":"Bearer caller"}}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let http = http_of(&prepared);
    assert_eq!(header(&http.headers, "x-body").as_deref(), Some("one"));
    assert_eq!(header(&http.headers, "x-shared").as_deref(), Some("extra"));
    assert_eq!(header(&http.headers, "x-extra").as_deref(), Some("two"));
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        Some("Bearer caller"),
        "the SDK path keeps the caller's Authorization over the deployment key"
    );
    assert_eq!(
        header(&http.headers, "content-type").as_deref(),
        Some("application/json")
    );
    let body = body_of(&prepared);
    assert!(!body.contains_key("headers"), "{body:?}");
    assert!(!body.contains_key("extra_headers"), "{body:?}");
}

#[test]
fn native_prepared_debug_redacts_caller_authorization() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let mut operation = chat(Some("g"), false);
    let OperationRequest::Chat(chat) = &mut operation else {
        panic!("a chat operation");
    };
    chat.request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"Authorization":"Bearer native-sentinel"}}"#,
    )
    .expect("the request");
    let prepared = Provider::SelfHosted(SelfHosted::Ollama)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared Ollama call");
    let PreparedRequest::SelfHosted(SelfHostedPrepared::Native(
        crate::self_hosted_dispatch::native::NativeCall::Chat(call),
    )) = &prepared
    else {
        panic!("a native chat call");
    };
    assert_eq!(
        call.headers
            .as_ref()
            .unwrap()
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer native-sentinel")
    );
    let printed = format!("{prepared:?}");
    assert!(!printed.contains("native-sentinel"), "{printed}");
}

#[test]
fn lm_studio_experimental_handler_uses_base_handler_authorization_precedence() {
    for (experimental, expected) in [(false, "Bearer caller"), (true, "Bearer sk-own")] {
        let self_hosted = server_runtime(NO_SETTINGS, &[]);
        let config = ConfigLoader {
            lookup: BTreeMap::from([(
                String::from("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER"),
                experimental.to_string(),
            )]),
        }
        .load("model_list: []\n")
        .expect("the config");
        let policy = Arc::new(
            betterlite_config::proxy::ProxyPolicy::resolve(
                &betterlite_config::types::ProxyTrust::default(),
                &BTreeMap::new(),
            )
            .expect("the proxy policy"),
        );
        let client = Arc::new(betterlite_http::proxy::ProxiedClient::outbound(&policy).unwrap());
        let regional = Arc::new(
            RegionalRuntime::new(&config, &client, Arc::new(ModelCatalog::default()))
                .expect("the regional runtime"),
        );
        let mut built = deployment("http://host:8000/v1", Some("sk-own"), Some(&self_hosted));
        built.regional = Some(regional);
        let mut operation = chat(Some("g"), false);
        let OperationRequest::Chat(chat) = &mut operation else {
            panic!("a chat operation");
        };
        chat.request = ChatRequest::parse(
            br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"Authorization":"Bearer caller"}}"#,
        )
        .expect("the request");
        let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
            .prepare(&operation, &built, &catalog())
            .expect("the prepared LM Studio request");
        assert_eq!(
            header(&http_of(&prepared).headers, "authorization").as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn streaming_lm_studio_preserves_the_callers_accept_header() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let mut operation = chat(Some("g"), true);
    let OperationRequest::Stream(chat) = &mut operation else {
        panic!("a stream operation");
    };
    chat.request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"headers":{"Accept":"application/x-caller-stream"}}"#,
    )
    .expect("the request");
    let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared LM Studio stream");
    assert_eq!(
        header(&http_of(&prepared).headers, "accept").as_deref(),
        Some("application/x-caller-stream")
    );
}
