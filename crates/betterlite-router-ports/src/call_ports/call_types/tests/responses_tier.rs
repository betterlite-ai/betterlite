use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Executor, Responses as _};
use betterlite_sdk::router_generic::RouterGeneric;
use serde_json::from_str;

use super::{ResponsesAdapter, services};
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::routed;
use crate::completion_ports::tests::routes::pre_routing_hook::{Hooked, TierHook, tier_hook};
use crate::completion_ports::tests::support::{
    entry, fallbacks_adapter, lock, parts, server_error, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

// a responses executor that fails on the tier's model and answers on any other, recording each model it was sent
#[derive(Default)]
struct TierModelFails(Mutex<Vec<String>>);

#[async_trait]
impl GenericCallExecutor for TierModelFails {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let Some(Json::Text(model)) = request.args.get("model") else {
            panic!("the attempt sends the deployment's model");
        };
        lock(&self.0).push(model.clone());
        if model == "openai/gpt-4o-mini" {
            return Err(GenericError::from(server_error()));
        }
        Ok(GenericOutcome::Json(from_str(r#"{"id": "resp"}"#).unwrap()))
    }
}

fn hooked_responses(hook: &Arc<TierHook>) -> ResponsesAdapter {
    let entries = vec![
        entry("chat", "dep-marker", "openai/gpt-4o"),
        entry("tier", "dep-tier", "openai/gpt-4o-mini"),
        entry("backup", "dep-backup", "openai/gpt-4.1"),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    install_applied(
        &router,
        &[
            ("fallbacks", r#"[{"tier": ["backup"]}]"#),
            ("num_retries", "0"),
        ],
    );
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut ports = services(Arc::clone(&router), &source);
    let hooked = routed(Arc::clone(&router), Hooked(Arc::clone(hook)));
    Arc::get_mut(&mut ports.completion.parts).unwrap().routing = Arc::new(hooked);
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

// Router.aresponses shares the metadata its hook stamped with the fallback walk, so the chain configured only for the tier runs
#[tokio::test]
async fn a_responses_call_falls_back_along_the_failed_tiers_chain() {
    let hook = tier_hook(None, None);
    let adapter = hooked_responses(&hook);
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
