use betterlite_models::decisions::Json;

use super::support::{Harness, chat_request, deployment, lock, object, settings, text};
use crate::router_completion::types::RouterChains;

fn chain(group: &str, target: &str) -> Json {
    let entry = object(&[(group, Json::List(vec![text(target)]))]);
    Json::List(vec![Json::Object(entry)])
}

#[tokio::test]
async fn applied_chains_walk_the_router_chain_when_the_settings_name_none() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    *lock(&harness.fallbacks.chains) = RouterChains {
        fallbacks: Some(chain("group", "backup")),
        context_window_fallbacks: Some(chain("group", "long")),
    };
    harness
        .router
        .acompletion(chat_request("group"), None, None)
        .await
        .expect("the fallback executor answers");
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].fallbacks, chain("group", "backup"));
    assert_eq!(runs[0].context_window_fallbacks, chain("group", "long"));
    assert_eq!(runs[0].content_policy_fallbacks, Json::Null);
}

#[tokio::test]
async fn applied_chains_lose_to_the_request_chain() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    *lock(&harness.fallbacks.chains) = RouterChains {
        fallbacks: Some(chain("group", "backup")),
        context_window_fallbacks: None,
    };
    let mut call = chat_request("group");
    call.insert(String::from("fallbacks"), chain("group", "mine"));
    harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the fallback executor answers");
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs[0].fallbacks, chain("group", "mine"));
    assert_eq!(runs[0].context_window_fallbacks, Json::Null);
}
