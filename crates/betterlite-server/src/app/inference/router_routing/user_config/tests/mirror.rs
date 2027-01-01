#![cfg(test)]

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::ports::{ReasoningSteps, StreamWrappers};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, Deployment, RouterStream, StreamTakeover,
};
use tokio::sync::{Barrier, Notify};
use tokio::time::timeout;

use super::{UNREACHABLE, chat, logging, memory_cache, proxy, serving};
use crate::api::response_tail::header_input;
use crate::app::inference::router_routing::user_config::cache::cached_completion;
use crate::app::inference::user_router::{UserRouter, UserRouterSource};
use crate::cache_routes::live::LiveCache;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::state::ServerState;

const KEY: &str = "x-litellm-cache-key";
const FRAMES: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

// Set the deployment's silent_model only after both responses are in the cache.
struct Mirrored {
    inner: Arc<dyn ReasoningSteps>,
}

impl ReasoningSteps for Mirrored {
    fn drop_effort(&self, deployment: &Deployment, model: &str, request: &mut RequestMap) {
        self.inner.drop_effort(deployment, model, request);
    }

    fn params(&self, deployment: &Deployment, request: &RequestMap) -> JsonObject {
        let mut params = self.inner.params(deployment, request);
        if deployment.model_name == "primary" {
            params.insert("silent_model".to_owned(), Json::Text("shadow".to_owned()));
        }
        params
    }
}

// Both lookups finish before either takeover. The mirror then wraps first.
struct Overlap {
    inner: Arc<dyn StreamWrappers>,
    lookups: Barrier,
    wrapped: Notify,
    shadow: OnceLock<JsonObject>,
}

#[async_trait]
impl ResponseMetadataUpdater for Overlap {
    async fn update(&self, _hidden: Option<&mut JsonObject>, update: MetadataUpdate<'_>) {
        self.lookups.wait().await;
        if update.logging.is_some() {
            self.wrapped.notified().await;
        }
    }
}

impl StreamWrappers for Overlap {
    fn wrap(&self, takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        let mirror = takeover.attempt.logging().is_none();
        let stream = self.inner.wrap(takeover);
        if mirror {
            self.shadow.set(stream.hidden_params()).unwrap();
            self.wrapped.notify_one();
        }
        stream
    }
}

async fn headers(state: &ServerState, router: &RouterCompletion, name: &str) -> HeaderMap {
    let data = chat(name, true);
    let request = transcode(&data).unwrap();
    let handle = logging(0.0_f64);
    let answer = router
        .acompletion(request, Some(&handle), None)
        .await
        .unwrap();
    let AsyncAnswer::Stream(mut stream) = answer else {
        panic!("expected a stream");
    };
    assert!(stream.next_chunk().await.unwrap().is_some());
    let hidden = transcode(&stream.hidden_params()).unwrap();
    while stream.next_chunk().await.unwrap().is_some() {}
    stream.close().await;
    let input = header_input(KeyHeaderView::default(), None, &hidden, &data, None);
    custom_headers(&input, state.config.sections.detailed_timing)
}

async fn warmed(state: &Arc<ServerState>) -> (UserRouter, HeaderMap, HeaderMap) {
    let first = serving("text/event-stream", FRAMES);
    let second = serving("text/event-stream", FRAMES);
    let config = format!(
        r#"{{"cache_responses":true,"num_retries":0,"model_list":[
        {{"model_name":"primary","model_info":{{"id":"one"}},"litellm_params":{{"model":"openai/gpt-4o","api_key":"one","api_base":"http://{}/v1"}}}},
        {{"model_name":"shadow","model_info":{{"id":"two"}},"litellm_params":{{"model":"openai/gpt-4o-mini","api_key":"two","api_base":"http://{}/v1"}}}}]}}"#,
        first.address, second.address
    );
    let source = UserRouterSource {
        state: Arc::clone(state),
    };
    let user = source
        .build(serde_json::from_str(&config).unwrap())
        .await
        .unwrap();
    let router = cached_completion(state, &user.calls.completion);
    assert!(!headers(state, &router, "primary").await.contains_key(KEY));
    assert!(!headers(state, &router, "shadow").await.contains_key(KEY));
    first.finish().unwrap();
    second.finish().unwrap();
    state.shared.cache_writes.wait_idle().await;
    let primary = headers(state, &router, "primary").await;
    let shadow = headers(state, &router, "shadow").await;
    (user, primary, shadow)
}

#[tokio::test]
async fn a_concurrent_silent_model_replay_keeps_the_primary_cache_key_header() {
    let state = proxy(UNREACHABLE);
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
    let (user, primary, shadow) = warmed(&state).await;
    assert_ne!(primary.get(KEY).unwrap(), shadow.get(KEY).unwrap());
    let mut router = cached_completion(&state, &user.calls.completion);
    let parts = Arc::get_mut(&mut router.parts).unwrap();
    parts.reasoning = Arc::new(Mirrored {
        inner: Arc::clone(&parts.reasoning),
    });
    let overlap = Arc::new(Overlap {
        inner: Arc::clone(&parts.streams),
        lookups: Barrier::new(2),
        wrapped: Notify::new(),
        shadow: OnceLock::new(),
    });
    parts.metadata = Arc::<Overlap>::clone(&overlap);
    parts.streams = Arc::<Overlap>::clone(&overlap);
    let concurrent = timeout(Duration::from_secs(10), headers(&state, &router, "primary"))
        .await
        .unwrap();
    assert_eq!(concurrent.get(KEY).unwrap(), primary.get(KEY).unwrap());
    let hidden = overlap.shadow.get().unwrap();
    assert_eq!(hidden.get("cache_hit"), Some(&Json::Bool(true)));
    let expected = shadow.get(KEY).unwrap().to_str().unwrap();
    assert_eq!(
        hidden.get("cache_key"),
        Some(&Json::Text(expected.to_owned()))
    );
}
