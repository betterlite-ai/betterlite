use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::{fallback_plans, weighted_failover};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_create::RouterBatchCreate;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Executor, Responses as _};
use betterlite_sdk::router_generic::ports::MessagesAttempt;
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use rstest::rstest;
use serde_json::from_str;

use super::{EVENT, Fake, Feed, ResponsesAdapter, services};
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::call_ports::messages_attempt::{MessagesAttemptAdapter, MessagesConfig};
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::routed;
use crate::completion_ports::tests::routes::pre_routing_hook::{Hooked, TierHook, tier_hook};
use crate::completion_ports::tests::support::{
    entry, fallbacks_adapter, lock, parts, server_error, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

// The selected tier and the optional intermediate provider both fail before output.
#[derive(Default)]
struct TierModelFails(Mutex<Vec<String>>);

#[async_trait]
impl GenericCallExecutor for TierModelFails {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let Some(Json::Text(model)) = request.args.get("model") else {
            panic!("the attempt sends the deployment's model");
        };
        {
            let mut seen = lock(&self.0);
            assert!(!seen.contains(model), "unexpected retry of {model}");
            seen.push(model.clone());
        }
        if request.args.get("stream") == Some(&Json::Bool(true)) {
            let frame = if model == "openai/gpt-4o-mini" {
                b"pre-output".as_slice()
            } else if model == "openai/gpt-4.1-mini" {
                b"middle-failure".as_slice()
            } else if request.call_type == "anthropic_messages" {
                PING
            } else {
                EVENT
            };
            return Ok(GenericOutcome::Stream(Box::new(Feed(Some(frame.to_vec())))));
        }
        if model == "openai/gpt-4o-mini" {
            return Err(GenericError::from(server_error()));
        }
        Ok(GenericOutcome::Json(from_str(r#"{"id": "resp"}"#).unwrap()))
    }
}

const DIRECT: &str = r#"[{"tier":["backup"]}]"#;
const VIA_MIDDLE: &str = r#"[{"tier":["middle"]},{"middle":["backup"]}]"#;

fn tier_ports(
    hook: &Arc<TierHook>,
    available: bool,
    chain: &str,
    deployment_timeout: Option<&str>,
) -> (Arc<ProxyRouter>, RouterGenericParts) {
    let mut entries = vec![
        entry("chat", "dep-marker", "openai/gpt-4o"),
        entry("middle", "dep-middle", "openai/gpt-4.1-mini"),
        entry("backup", "dep-backup", "openai/gpt-4.1"),
    ];
    if available {
        let mut tier = entry("tier", "dep-tier", "openai/gpt-4o-mini");
        if let Some(timeout) = deployment_timeout {
            tier.litellm_params
                .insert(String::from("timeout"), from_str(timeout).unwrap());
        }
        entries.push(tier);
    }
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    install_applied(&router, &[("fallbacks", chain), ("num_retries", "0")]);
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut ports = services(Arc::clone(&router), &source);
    let hooked = routed(Arc::clone(&router), Hooked(Arc::clone(hook)));
    Arc::get_mut(&mut ports.completion.parts).unwrap().routing = Arc::new(hooked);
    (router, ports)
}

fn hooked_responses(hook: &Arc<TierHook>, deployment_timeout: Option<&str>) -> ResponsesAdapter {
    let (router, ports) = tier_ports(hook, true, DIRECT, deployment_timeout);
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    ResponsesAdapter {
        source: Arc::clone(&source),
        generic: Arc::new(RouterGeneric::new(ports.clone(), Vec::new()).unwrap()),
        settings: Arc::clone(&ports.completion.settings),
        fallbacks: Arc::new(GenericFallbacksAdapter {
            source,
            config: fallbacks_adapter(router).config,
        }),
    }
}

const PING: &[u8] = b"event: ping\ndata: {\"type\":\"ping\"}\n\n";

#[rstest]
#[case::provider_failure(true, &["openai/gpt-4o-mini", "openai/gpt-4.1"])]
#[case::lookup_failure(false, &["openai/gpt-4.1"])]
#[tokio::test]
async fn batch_creation_follows_the_selected_tiers_chain(
    #[case] available: bool,
    #[case] expected: &[&str],
) {
    let (_, ports) = tier_ports(&tier_hook(None, None), available, DIRECT, None);
    let executor = Arc::new(TierModelFails::default());
    let batch = RouterBatchCreate::new(ports, Arc::<TierModelFails>::clone(&executor));
    let answer = batch
        .acreate_batch("chat", RequestMap::new())
        .await
        .unwrap();
    assert!(matches!(answer, GenericOutcome::Json(_)));
    assert_eq!(lock(&executor.0).as_slice(), expected);
}

fn messages_wrapper(router: Arc<ProxyRouter>) -> Arc<dyn MessagesAttempt> {
    let config = MessagesConfig {
        fallbacks: fallbacks_adapter(Arc::clone(&router)).config,
        plans: fallback_plans::Settings {
            fallbacks: router.applied_settings().fallbacks.clone().unwrap(),
            context_window_fallbacks: Vec::new(),
            content_policy_fallbacks: Vec::new(),
            max_fallbacks: 5,
            expose_router_debug_in_errors: false,
        },
        weighted_failover: weighted_failover::Settings::default(),
    };
    Arc::new(MessagesAttemptAdapter {
        source: Arc::new(router),
        config: Arc::new(config),
    })
}

#[rstest]
#[case::responses("aresponses", EVENT, DIRECT, &["openai/gpt-4o-mini","openai/gpt-4.1"])]
#[case::messages("anthropic_messages", PING, DIRECT, &["openai/gpt-4o-mini","openai/gpt-4.1"])]
#[case::plain_backup_also_fails("anthropic_messages", PING, VIA_MIDDLE, &["openai/gpt-4o-mini","openai/gpt-4.1-mini","openai/gpt-4.1"])]
#[tokio::test]
async fn opened_stream_uses_only_the_selected_tiers_backup(
    #[case] name: &str,
    #[case] expected: &[u8],
    #[case] chain: &str,
    #[case] providers: &[&str],
) {
    let hook = tier_hook(None, None);
    let executor = Arc::new(TierModelFails::default());
    let target: Executor = Arc::<TierModelFails>::clone(&executor);
    let mut args: RequestMap =
        from_str(r#"{"model":"chat","stream":true,"litellm_metadata":{}}"#).unwrap();
    let messages = name == "anthropic_messages";
    if messages {
        args.insert(
            String::from("messages"),
            from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap(),
        );
    } else {
        args.insert(String::from("input"), text("hi"));
    }
    let request = GenericRequest {
        call_type: name.to_owned(),
        args,
        caller: None,
        logging: None,
    };
    let result = if messages {
        let (router, ports) = tier_ports(&hook, true, chain, None);
        let generic = RouterGeneric::new(ports, Vec::new()).unwrap();
        generic
            .generic_call_with_fallbacks(target, Some(messages_wrapper(router)), request)
            .await
    } else {
        hooked_responses(&hook, None)
            .responses(request, target)
            .await
    };
    let GenericOutcome::Stream(mut stream) = result.unwrap() else {
        panic!("the tier should open a stream");
    };
    assert_eq!(lock(&executor.0).as_slice(), ["openai/gpt-4o-mini"]);
    assert_eq!(
        stream.next_chunk().await.unwrap().as_deref(),
        Some(expected)
    );
    assert_eq!(lock(&executor.0).as_slice(), providers);
}

#[tokio::test]
async fn passthrough_keeps_the_unavailable_tiers_edits_and_removals() {
    let rows = vec![entry("chat", "dep-marker", "openai/gpt-4o")];
    let router = Arc::new(ProxyRouter::build(parts(rows)).unwrap());
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut ports = services(Arc::clone(&router), &source);
    let hook = tier_hook(Some(r#"{"timeout":17,"max_tokens":64}"#), None);
    Arc::get_mut(&mut ports.completion.parts).unwrap().routing =
        Arc::new(routed(router, Hooked(hook)));
    let generic = RouterGeneric::new(ports, Vec::new()).unwrap();
    let request = GenericRequest {
        call_type: String::from("aresponses"),
        args: from_str(r#"{"model":"chat","input":"hello","timeout":1,"max_completion_tokens":800,"litellm_metadata":{},"passthrough_on_no_deployment":true}"#).unwrap(),
        logging: None,
        caller: None,
    };
    let result = generic
        .generic_call_with_fallbacks(Arc::new(Fake), None, request)
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(sent)) = result else {
        panic!("expected the passthrough provider arguments");
    };
    assert_eq!(sent["model"], text("chat"));
    assert_eq!(sent["timeout"], from_str::<Json>("17").unwrap());
    assert_eq!(sent["max_output_tokens"], from_str::<Json>("64").unwrap());
    assert!(!sent.contains_key("max_completion_tokens"));
    let Json::Object(metadata) = &sent["litellm_metadata"] else {
        panic!("missing routing metadata");
    };
    assert_eq!(metadata["pre_routing_selected_model"], text("tier"));
}

#[rstest]
#[case::marker_only(None, None, "1.0")]
#[case::deployment(Some("30"), None, "30.0")]
#[case::caller(Some("30"), Some("7"), "7.0")]
#[tokio::test]
async fn responses_deployment_timeout_overrides_the_forwarded_marker_timeout(
    #[case] deployment: Option<&str>,
    #[case] caller: Option<&str>,
    #[case] expected: &str,
) {
    let mut hook = tier_hook(None, None);
    Arc::get_mut(&mut hook).unwrap().marker_timeout = Some(from_str("1").unwrap());
    let adapter = hooked_responses(&hook, deployment);
    let mut args: RequestMap = from_str(r#"{"model":"chat","input":"hello"}"#).unwrap();
    if let Some(timeout) = caller {
        args.insert(String::from("timeout"), from_str(timeout).unwrap());
    }
    let request = GenericRequest {
        call_type: String::from("aresponses"),
        args,
        logging: None,
        caller: None,
    };
    let outcome = adapter.responses(request, Arc::new(Fake)).await.unwrap();
    let GenericOutcome::Json(Json::Object(sent)) = outcome else {
        panic!("expected the arguments the provider received");
    };
    assert_eq!(sent["model"], text("openai/gpt-4o-mini"));
    assert_eq!(sent["timeout"], from_str::<Json>(expected).unwrap());
    assert!(!sent.contains_key("_alias_marker_forwarded_params"));
}

// Router.aresponses shares the metadata its hook stamped with the fallback walk, so the chain configured only for the tier runs
#[tokio::test]
async fn a_responses_call_falls_back_along_the_failed_tiers_chain() {
    let hook = tier_hook(None, None);
    let adapter = hooked_responses(&hook, None);
    let executor = Arc::new(TierModelFails::default());
    let shared: Executor = Arc::<TierModelFails>::clone(&executor);
    let request = GenericRequest {
        call_type: String::from("aresponses"),
        args: RequestMap::from([
            (String::from("model"), text("chat")),
            (String::from("input"), text("hello")),
            (String::from("litellm_metadata"), from_str("{}").unwrap()),
        ]),
        logging: None,
        caller: None,
    };
    let answer = adapter.responses(request, shared).await.unwrap();
    let GenericOutcome::Json(Json::Object(body)) = answer else {
        panic!("the backup answers a whole response");
    };
    assert_eq!(body.get("id"), Some(&text("resp")));
    assert_eq!(
        *lock(&executor.0),
        vec![
            String::from("openai/gpt-4o-mini"),
            String::from("openai/gpt-4.1")
        ]
    );
    let models: Vec<String> = lock(&hook.models)
        .iter()
        .map(|(model, _)| model.clone())
        .collect();
    assert_eq!(models, vec![String::from("chat"), String::from("backup")]);
}
