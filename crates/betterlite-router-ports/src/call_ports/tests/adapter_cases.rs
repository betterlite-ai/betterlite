use std::sync::Arc;

use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::tag_routing::request::ROUTING_REQUEST_TAGS_KEY;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Deployment;
use betterlite_sdk::router_generic::ports::{
    EndpointModels, FallbackControls, GenericDeployments, GenericFallbacks, GenericProviders,
};
use betterlite_sdk::router_single_calls::ports::BlockingFallbacks;

use super::support::{
    Absent, assert_seconds, chat_request, deployments_config, entry, fallbacks_with_retries,
    first_deployment, generic_fallbacks, json, parts, seconds_of, two_deployments,
};
use crate::call_ports::controls::FallbackControlsAdapter;
use crate::call_ports::deployments::GenericDeploymentsAdapter;
use crate::call_ports::endpoints::EndpointModelsAdapter;
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::call_ports::providers::GenericProvidersAdapter;
use crate::proxy_router::router::ProxyRouter;

const RETRY_SKIPPED_KEY: &str = "__b8630_retry_skipped";

fn rich_deployment() -> Deployment {
    let params = r#"{"model":"openai/gpt-4o","api_base":"https://api.example","tags":["dep-tag",7],"litellm_credential_name":"cred-1","tools":[{"name":"dep-tool"}],"tool_choice":"auto"}"#;
    let info = r#"{"id":"dep-a","owned_by":"owner"}"#;
    Deployment {
        model_name: String::from("dep-a"),
        litellm_params: serde_json::from_str::<JsonObject>(params).unwrap(),
        model_info: serde_json::from_str::<JsonObject>(info).unwrap(),
    }
}

fn rich_request() -> RequestMap {
    RequestMap::from([
        (
            String::from("metadata"),
            json(r#"{"tags":["req-tag", 5],"keep":"yes"}"#),
        ),
        (String::from("model_info"), json(r#"{"old":true}"#)),
        (String::from("tools"), json(r#"[{"name":"req-tool"}]"#)),
        (String::from("tool_choice"), json("\"none\"")),
        (String::from("_alias_marker_forwarded_params"), json("{}")),
        (String::from(RETRY_SKIPPED_KEY), json("true")),
        (
            String::from("_excluded_deployment_ids"),
            json(r#"["dep-b"]"#),
        ),
    ])
}

#[test]
fn controls_copies_selected_keys() {
    let adapter = FallbackControlsAdapter {
        source: Arc::new(two_deployments()),
    };
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("fallbacks"), json(r#"[{"chat":["backup"]}]"#)),
        (String::from("context_window_fallbacks"), json("null")),
        (
            String::from("content_policy_fallbacks"),
            json(r#"[{"chat":["backup"]}]"#),
        ),
        (String::from("num_retries"), json("2")),
        (
            String::from("model_group_retry_policy"),
            json(r#"{"chat":{}}"#),
        ),
        (String::from("extra"), json("\"ignored\"")),
    ]);
    let controls = FallbackControls::controls(&adapter, &request);
    assert_eq!(controls.len(), 5);
    assert_eq!(
        controls.get("fallbacks"),
        Some(&json(r#"[{"chat":["backup"]}]"#))
    );
    assert_eq!(controls.get("context_window_fallbacks"), Some(&Json::Null));
    assert_eq!(controls.get("num_retries"), Some(&json("2")));
    assert!(controls.contains_key("model_group_retry_policy"));
    assert!(!controls.contains_key("model"));
    assert!(!controls.contains_key("extra"));
}

#[test]
fn providers_declared_prefixes() {
    let router = two_deployments();
    let adapter = GenericProvidersAdapter {
        source: Arc::new(Arc::clone(&router)),
    };
    let declared = JsonObject::from([
        (
            String::from("custom_llm_provider"),
            json("\"custom-provider\""),
        ),
        (String::from("model"), json("\"openai/gpt-4o\"")),
    ]);
    assert_eq!(
        GenericProviders::provider(&adapter, &declared),
        Some(String::from("custom-provider"))
    );
    let empty_declared = JsonObject::from([
        (String::from("custom_llm_provider"), json("\"\"")),
        (String::from("model"), json("\"openai/gpt-4o\"")),
    ]);
    assert_eq!(
        GenericProviders::provider(&adapter, &empty_declared),
        Some(String::from("openai"))
    );
    let non_text = JsonObject::from([
        (String::from("custom_llm_provider"), json("7")),
        (String::from("model"), json("\"cohere/command-r\"")),
    ]);
    assert_eq!(
        GenericProviders::provider(&adapter, &non_text),
        Some(String::from("cohere"))
    );
}

#[test]
fn providers_fallbacks_registry() {
    let router = two_deployments();
    let adapter = GenericProvidersAdapter {
        source: Arc::new(Arc::clone(&router)),
    };
    let inferred = JsonObject::from([(String::from("model"), json("\"gpt-4o\""))]);
    let expected = (router.inferred)("gpt-4o");
    assert_eq!(expected.as_deref(), Some("openai"));
    assert_eq!(GenericProviders::provider(&adapter, &inferred), expected);
    let unknown = JsonObject::from([(
        String::from("model"),
        json("\"unknown-provider-xyz/model\""),
    )]);
    assert_eq!(
        GenericProviders::provider(&adapter, &unknown),
        (router.inferred)("unknown-provider-xyz/model")
    );
    let venice = JsonObject::from([(String::from("model"), json("\"veniceai/gpt-4o\""))]);
    assert_eq!(
        GenericProviders::provider(&adapter, &venice),
        (router.inferred)("veniceai/gpt-4o")
    );
    assert_eq!(
        GenericProviders::provider(&adapter, &JsonObject::new()),
        None
    );
    let empty_model = JsonObject::from([(String::from("model"), json("\"\""))]);
    assert_eq!(GenericProviders::provider(&adapter, &empty_model), None);
}

#[test]
fn provider_registry_inference() {
    let mut router = two_deployments();
    Arc::get_mut(&mut router).unwrap().inferred = Box::new(|_| None);
    let adapter = GenericProvidersAdapter {
        source: Arc::new(Arc::clone(&router)),
    };
    let params = JsonObject::from([(String::from("model"), json("\"veniceai/gpt-4o\""))]);
    assert_eq!(GenericProviders::provider(&adapter, &params), None);
}

#[test]
fn endpoints_rewrite_plain_models() {
    let adapter = EndpointModelsAdapter {
        source: Arc::new(two_deployments()),
    };
    assert_eq!(
        adapter.rewrite(
            "/v1/chat/completions",
            "chat",
            "plain-model",
            &RequestMap::new()
        ),
        "/v1/plain-model/completions"
    );
    let request = RequestMap::from([
        (String::from("custom_llm_provider"), json("\"cohere\"")),
        (String::from("api_base"), json("\"https://api.example\"")),
    ]);
    assert_eq!(
        adapter.rewrite("/v1/chat/completions", "chat", "cohere/command-r", &request),
        "/v1/command-r/completions"
    );
}

#[test]
fn endpoints_use_router_known_model_names() {
    let router = Arc::new(
        ProxyRouter::build(parts(vec![entry(
            "openai/gpt-4o",
            "dep-a",
            "openai/gpt-4o",
        )]))
        .unwrap(),
    );
    let adapter = EndpointModelsAdapter {
        source: Arc::new(Arc::clone(&router)),
    };
    let endpoint = "/v1/models/request-model";
    let rewritten = EndpointModels::rewrite(
        &adapter,
        endpoint,
        "request-model",
        "openai/gpt-4o",
        &RequestMap::new(),
    );
    assert_eq!(rewritten, "/v1/models/gpt-4o");
}

#[test]
fn deployments_metadata_merges() {
    let router = two_deployments();
    let deployment = rich_deployment();
    let mut request = rich_request();
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(JsonObject::new())),
    };
    GenericDeployments::update(&adapter, &deployment, &mut request, "acompletion").unwrap();
    assert!(!request.contains_key("_alias_marker_forwarded_params"));
    assert!(!request.contains_key(RETRY_SKIPPED_KEY));
    assert!(!request.contains_key("_excluded_deployment_ids"));
    assert_eq!(
        request.get("model_info"),
        Some(&Json::Object(deployment.model_info.clone()))
    );
    assert_eq!(
        request.get("tools"),
        Some(&json(r#"[{"name":"dep-tool"},{"name":"req-tool"}]"#))
    );
    assert_eq!(request.get("tool_choice"), Some(&json("\"none\"")));
    assert_eq!(request.get("timeout"), Some(&Json::Null));
}

#[test]
fn deployments_metadata_fields() {
    let router = two_deployments();
    let deployment = rich_deployment();
    let mut request = rich_request();
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(JsonObject::new())),
    };
    GenericDeployments::update(&adapter, &deployment, &mut request, "acompletion").unwrap();
    let metadata_key = router_metadata_key(Some("acompletion"));
    assert_eq!(metadata_key, "metadata");
    let Some(Json::Object(meta)) = request.get(metadata_key) else {
        panic!("expected route metadata");
    };
    assert_eq!(meta.get("deployment"), Some(&json("\"openai/gpt-4o\"")));
    assert_eq!(meta.get("deployment_model_name"), Some(&json("\"dep-a\"")));
    assert_eq!(meta.get("api_base"), Some(&json("\"https://api.example\"")));
    assert_eq!(meta.get("keep"), Some(&json("\"yes\"")));
    assert_eq!(
        meta.get("tags"),
        Some(&json(r#"["req-tag","dep-tag","Credential: cred-1"]"#))
    );
    assert_eq!(
        meta.get(ROUTING_REQUEST_TAGS_KEY),
        Some(&json(r#"["req-tag"]"#))
    );
}

#[test]
fn deployments_routing_tags() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(JsonObject::new())),
    };
    let mut bare = RequestMap::from([(String::from("metadata"), json(r#"{"tags":["req-tag"]}"#))]);
    GenericDeployments::update(&adapter, &deployment, &mut bare, "acompletion").unwrap();
    let Some(Json::Object(bare_meta)) = bare.get("metadata") else {
        panic!("expected metadata");
    };
    assert_eq!(
        bare_meta.get(ROUTING_REQUEST_TAGS_KEY),
        Some(&json(r#"["req-tag"]"#))
    );
    let existing = JsonObject::from([
        (String::from("tags"), json(r#"["req-tag"]"#)),
        (String::from(ROUTING_REQUEST_TAGS_KEY), json("\"custom\"")),
    ]);
    let mut kept = RequestMap::from([(String::from("metadata"), Json::Object(existing))]);
    GenericDeployments::update(&adapter, &deployment, &mut kept, "acompletion").unwrap();
    let Some(Json::Object(kept_meta)) = kept.get("metadata") else {
        panic!("expected metadata");
    };
    assert_eq!(
        kept_meta.get(ROUTING_REQUEST_TAGS_KEY),
        Some(&json("\"custom\""))
    );
}

#[test]
fn deployments_choice_credentials() {
    let router = two_deployments();
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(JsonObject::new())),
    };
    let with_choice = Deployment {
        model_name: String::from("dep-a"),
        litellm_params: JsonObject::from([
            (String::from("model"), json("\"openai/gpt-4o\"")),
            (String::from("tool_choice"), json("\"auto\"")),
            (String::from("litellm_credential_name"), json("\"\"")),
            (String::from("tags"), json(r#"["dep-tag"]"#)),
        ]),
        model_info: JsonObject::new(),
    };
    let mut request = chat_request("chat");
    GenericDeployments::update(&adapter, &with_choice, &mut request, "acompletion").unwrap();
    assert_eq!(request.get("tool_choice"), Some(&json("\"auto\"")));
    let Some(Json::Object(meta)) = request.get("metadata") else {
        panic!("expected metadata");
    };
    assert_eq!(meta.get("tags"), Some(&json(r#"["dep-tag"]"#)));
    let null_choice = Deployment {
        model_name: String::from("dep-a"),
        litellm_params: JsonObject::from([
            (String::from("model"), json("\"openai/gpt-4o\"")),
            (String::from("tool_choice"), Json::Null),
        ]),
        model_info: JsonObject::new(),
    };
    let mut bare = chat_request("chat");
    GenericDeployments::update(&adapter, &null_choice, &mut bare, "acompletion").unwrap();
    assert!(!bare.contains_key("tool_choice"));
}

#[test]
fn deployments_clientside_credentials_get_new_identity() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(JsonObject::new())),
    };
    let mut request = RequestMap::from([
        (String::from("api_key"), json("\"sk-caller\"")),
        (String::from("metadata"), json(r#"{"model_group":"chat"}"#)),
    ]);
    GenericDeployments::update(&adapter, &deployment, &mut request, "acompletion").unwrap();
    let Some(Json::Object(model_info)) = request.get("model_info") else {
        panic!("expected model info");
    };
    assert_ne!(model_info.get("id"), deployment.model_info.get("id"));
    assert_eq!(
        model_info.get("original_model_id"),
        deployment.model_info.get("id")
    );
}

#[test]
fn deployments_defaults_merge() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let defaults = JsonObject::from([
        (String::from("temperature"), json("0.5")),
        (String::from("max_tokens"), json("99")),
        (String::from("skipped"), Json::Null),
        (
            String::from("metadata"),
            json(r#"{"default_key":"dv","keep":"replaced"}"#),
        ),
    ]);
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(defaults)),
    };
    let mut request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("temperature"), json("0.1")),
        (String::from("metadata"), json(r#"{"keep":"request"}"#)),
    ]);
    GenericDeployments::update(&adapter, &deployment, &mut request, "acompletion").unwrap();
    assert_eq!(request.get("temperature"), Some(&json("0.1")));
    assert_eq!(request.get("max_tokens"), Some(&json("99")));
    assert!(!request.contains_key("skipped"));
    let Some(Json::Object(meta)) = request.get("metadata") else {
        panic!("expected metadata");
    };
    assert_eq!(meta.get("keep"), Some(&json("\"replaced\"")));
    assert_eq!(meta.get("default_key"), Some(&json("\"dv\"")));
    assert_eq!(
        meta.get("deployment_model_name"),
        Some(&Json::Text(deployment.model_name.clone()))
    );
}

#[test]
fn deployments_default_errors() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let defaults = JsonObject::from([(String::from("metadata"), json("\"bad\""))]);
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(deployments_config(defaults)),
    };
    let mut request = chat_request("chat");
    let error =
        GenericDeployments::update(&adapter, &deployment, &mut request, "acompletion").unwrap_err();
    assert_eq!(
        class_message(&error.class),
        "the metadata default must be an object"
    );
}

#[test]
fn deployments_timeout_selection() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let mut config = deployments_config(JsonObject::new());
    config.pass_through_timeout = Some(12.5_f64);
    config.timeout = Some(30.0_f64);
    let adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(config),
    };
    let mut generic = chat_request("chat");
    GenericDeployments::update(
        &adapter,
        &deployment,
        &mut generic,
        "_ageneric_api_call_with_fallbacks",
    )
    .unwrap();
    assert_seconds(
        seconds_of(generic.get("timeout").cloned().unwrap()),
        30.0_f64,
    );
    assert!(generic.contains_key("litellm_metadata"));
    assert!(!generic.contains_key("metadata"));
    let mut blocking = chat_request("chat");
    GenericDeployments::update(&adapter, &deployment, &mut blocking, "acompletion").unwrap();
    assert_seconds(
        seconds_of(blocking.get("timeout").cloned().unwrap()),
        30.0_f64,
    );
    assert!(blocking.contains_key("metadata"));
}

#[test]
fn deployments_request_timeout() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let mut timed = deployments_config(JsonObject::new());
    timed.request_timeout = Some(5.0_f64);
    let timed_adapter = GenericDeploymentsAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(timed),
    };
    let mut timed_request = chat_request("chat");
    GenericDeployments::update(
        &timed_adapter,
        &deployment,
        &mut timed_request,
        "acompletion",
    )
    .unwrap();
    assert_seconds(
        seconds_of(timed_request.get("timeout").cloned().unwrap()),
        5.0_f64,
    );
}

#[test]
fn fallbacks_update_metadata() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let mut request = chat_request("chat");
    GenericFallbacks::update(&adapter, "chat", &mut request, "metadata").unwrap();
    let Some(Json::Text(trace)) = request.get("litellm_trace_id") else {
        panic!("expected a trace id");
    };
    assert!(!trace.is_empty());
    let Some(Json::Object(meta)) = request.get("metadata") else {
        panic!("expected metadata");
    };
    assert_eq!(meta.get("model_group"), Some(&json("\"chat\"")));
    assert_eq!(meta.get("model_group_alias"), Some(&Json::Null));
}

#[test]
fn blocking_num_retries_config() {
    let adapter = BlockingFallbacksAdapter {
        source: Arc::new(Absent),
        config: fallbacks_with_retries(3),
    };
    assert_eq!(BlockingFallbacks::num_retries(&adapter), 3);
}
