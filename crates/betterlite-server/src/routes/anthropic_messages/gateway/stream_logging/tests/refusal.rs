#![cfg(test)]

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_router::chat_stream_fallback::ports::{Launch, StreamFailure};
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::native_stream_fallback::NativeStreamFallback;
use betterlite_router::native_stream_fallback::ports::{
    Arguments, FallbackLauncher, FallbackResponse, WrapperState,
};
use betterlite_router::native_stream_fallback::testing::{
    CloseLog, ScriptedFallback, ScriptedPrimary,
};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::{
    CALL_ID, HEAD, MODEL, TAIL, attempt_log, cached_server, deployment, last_request, logged,
    read_routed_stream, routed_stream, stream_reply,
};
use crate::spend::payload::cache::PRESET_CACHE_KEY;
use crate::state::ServerState;

const REFUSAL: &str = concat!(
    "event: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"hate"}},"usage":{"output_tokens":0}}"#,
    "\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

struct LiveBackup {
    server: Arc<ServerState>,
    logging: LoggingHandle,
}

#[async_trait]
impl FallbackLauncher for LiveBackup {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure> {
        assert!(matches!(
            launch.failure,
            ErrorClass::ContentPolicyViolation(_)
        ));
        let body = routed_stream(&self.server, "backup", Some(self.logging.clone())).await;
        {
            let state = self.logging.state.lock().unwrap();
            assert!(!state.litellm_params.contains_key(PRESET_CACHE_KEY));
            assert!(!state.model_call_details.contains_key("original_response"));
        }
        let hidden = body.hidden_params();
        let answer = read_routed_stream(body).await;
        Ok(FallbackResponse::Stream(Box::new(ScriptedFallback {
            steps: VecDeque::from([Ok(answer.into_bytes())]),
            model: MODEL.to_owned(),
            hidden,
            log: CloseLog::default(),
        })))
    }
}

async fn cached_refusal(server: &Arc<ServerState>, logging: LoggingHandle) -> NativeStreamFallback {
    let mut replay = routed_stream(server, "messages-test", Some(logging.clone())).await;
    let hidden_params = replay.hidden_params();
    assert_eq!(hidden_params.get("cache_hit"), Some(&Json::Bool(true)));
    {
        let state = logging.state.lock().unwrap();
        let details = &state.model_call_details;
        assert_eq!(details.get("cache_hit"), Some(&Json::Bool(true)));
        assert!(details.contains_key(CACHING_DETAILS));
        assert!(state.litellm_params.contains_key(PRESET_CACHE_KEY));
    }
    let frame = replay.next_chunk().await.unwrap().unwrap();
    let primary = ScriptedPrimary {
        steps: VecDeque::from([Ok(frame)]),
        model: "messages-test".to_owned(),
        log: CloseLog::default(),
    };
    let backup = LiveBackup {
        server: Arc::clone(server),
        logging,
    };
    let arguments = Arguments {
        model_group: primary.model.clone(),
        kwargs: IndexMap::new(),
        aliases: AliasMap::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: serde_json::from_str(r#"[{"messages-test":["backup"]}]"#)
            .unwrap(),
        can_fall_back: true,
        refusal_fallback_available: true,
    };
    NativeStreamFallback::new(
        Box::new(primary),
        Box::new(backup),
        WrapperState { hidden_params },
        arguments,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_logging_cached_refusal_bills_the_live_backup() {
    let primary = serve_each(vec![stream_reply(REFUSAL)]).unwrap();
    let backup = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let first = deployment("messages-test", "claude-sonnet-4-20250514", &primary);
    let second = deployment("backup", MODEL, &backup);
    let server = cached_server(&format!("model_list:\n{first}{second}"));
    let (runtime, recorder) = logged(&server);
    let warm = routed_stream(&server, "messages-test", None).await;
    assert_eq!(read_routed_stream(warm).await, REFUSAL);
    server.shared.cache_writes.wait_idle().await;
    assert!(
        last_request(primary)
            .await
            .body
            .contains("claude-sonnet-4-20250514")
    );

    let mut stream = cached_refusal(&server, attempt_log().logging).await;
    let answer = stream.next().await.unwrap().unwrap();
    assert_eq!(answer, format!("{HEAD}{TAIL}").as_bytes());
    assert_eq!(stream.next().await.unwrap(), None);
    assert!(last_request(backup).await.body.contains(MODEL));
    runtime.stop_workers().await;
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.payload.cache_hit, Some(false));
    // The backup charges one dollar per million input tokens and five per million output tokens.
    assert_eq!(event.payload.response_cost, Decimal::new(35, 6));
    assert!(!call.call_details.contains_key(CACHING_DETAILS));
    let Some(Json::Object(params)) = call.call_details.get("litellm_params") else {
        panic!("missing request parameters");
    };
    assert!(!params.contains_key(PRESET_CACHE_KEY));
}
