#![cfg(test)]

use super::super::fim::{FimCall, dispatch};
use crate::openai_dispatch::OpenAiResult;
use crate::openai_dispatch::logging::{LoggedCall, OpenAiLogger};
use crate::operation::OperationResult;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_http::client_kind::ClientKind;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_policy::transform_completion_request;
use betterlite_openai::text_completion_transport::call::TextCompletionRequest;
use betterlite_openai::text_completion_transport::logging::{
    CompletionLogger, PostCallRecord, PreCallRecord, StreamDefaults,
};
use betterlite_openai::text_completion_transport::sdk::{
    ClientConstructor, RawCompletion, SdkArguments, SdkError, TextCompletionSdk,
};
use betterlite_openai::text_completion_transport::{
    TextCompletionConfigs, TextCompletionTransport,
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use futures_util::stream;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::future::Future;
use std::future::ready;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Clone)]
struct Port {
    order: Arc<Mutex<Vec<&'static str>>>,
    streaming: bool,
}
impl TextCompletionSdk for Port {
    fn kind(&self) -> ClientKind {
        ClientKind::Sync
    }
    fn create(
        &self,
        data: &Object,
    ) -> impl Future<Output = Result<RawCompletion, SdkError>> + Send {
        self.order.lock().unwrap().push("send");
        assert_eq!(data.get("model").unwrap().as_str(), Some("mercury"));
        assert_eq!(data.get("max_tokens").unwrap().as_i64(), Some(8));
        assert!(data.contains_key("prompt"));
        let reply = if self.streaming {
            RawCompletion::Stream {
                status: 200,
                headers: HeaderMap::new(),
                body: Box::pin(stream::empty()),
            }
        } else {
            RawCompletion::Buffered { status: 200, headers: HeaderMap::new(), body: br#"{"id":"completion","object":"text_completion","created":1,"model":"mercury","choices":[{"text":"hello","index":0,"finish_reason":"stop"}]}"#.to_vec() }
        };
        ready(Ok(reply))
    }
}
impl ClientConstructor for Port {
    type Client = Self;
    fn construct(
        &self,
        _arguments: &SdkArguments,
        _kind: ClientKind,
    ) -> Result<Option<Self>, SdkError> {
        Err(SdkError::Other {
            message: String::from("the supplied client must be preserved"),
        })
    }
}
impl CompletionLogger for Port {
    fn pre_call(&mut self, record: PreCallRecord) -> Result<(), PrePostError> {
        if record.api_base.as_deref() != Some("https://mock.test/fim") {
            return Err(PrePostError::CallbackFailed {
                message: String::from("the FIM base must be preserved"),
            });
        }
        let Ok(mut calls) = self.order.lock() else {
            return Err(PrePostError::CallbackFailed {
                message: String::from("the call order lock was poisoned"),
            });
        };
        calls.push("pre");
        Ok(())
    }
    fn post_call(&mut self, _record: PostCallRecord) {
        self.order.lock().unwrap().push("inner-post");
    }
    fn stream_defaults(&self) -> StreamDefaults {
        StreamDefaults {
            stream_options: None,
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: BTreeMap::default(),
        }
    }
}
impl OpenAiLogger for Port {
    fn post_call(&mut self, _record: LoggedCall) {
        self.order.lock().unwrap().push("outer-post");
    }
    fn completion(&mut self) -> &mut dyn CompletionLogger {
        self
    }
}

#[rstest]
#[case::sync_chat(Awaiting::Sync, Streaming::Off, false, "chat", vec!["pre", "send", "inner-post"])]
#[case::sync_text(Awaiting::Sync, Streaming::Off, true, "text", vec!["pre", "send", "inner-post"])]
#[case::async_text(Awaiting::Async, Streaming::Off, false, "text", vec!["pre", "outer-post", "send", "inner-post"])]
#[case::sync_stream(Awaiting::Sync, Streaming::On, false, "stream", vec!["pre", "send", "outer-post"])]
#[case::async_stream(Awaiting::Async, Streaming::On, false, "stream", vec!["pre", "outer-post", "send"])]
#[tokio::test]
async fn fim_dispatch_keeps_client_projection_and_hook_order(
    #[case] awaiting: Awaiting,
    #[case] streaming: Streaming,
    #[case] text_completion: bool,
    #[case] expected: &str,
    #[case] order: Vec<&str>,
) {
    let mut port = Port {
        order: Arc::new(Mutex::new(Vec::new())),
        streaming: matches!(streaming, Streaming::On),
    };
    let transport = TextCompletionTransport {
        constructor: port.clone(),
        configs: CONFIGS,
        now: system_instant,
        next_id: Uuid::new_v4,
    };
    let client = port.clone();
    let settings = Settings::default();
    let call = FimCall {
        request: request(awaiting, streaming),
        settings: &settings,
        text_completion,
        supplied: Some(&client),
    };
    let result = dispatch(call, transport, &mut port).await.unwrap();
    let kind = if matches!(result, OperationResult::Chat(_)) {
        "chat"
    } else if matches!(result, OperationResult::OpenAi(OpenAiResult::Text(_))) {
        "text"
    } else {
        assert!(matches!(
            result,
            OperationResult::OpenAi(OpenAiResult::TextStream(_))
        ));
        "stream"
    };
    assert_eq!(kind, expected);
    assert_eq!(*port.order.lock().unwrap(), order);
}

#[derive(Clone, Copy)]
enum Awaiting {
    Sync,
    Async,
}

#[derive(Clone, Copy)]
enum Streaming {
    Off,
    On,
}

fn request(awaiting: Awaiting, streaming: Streaming) -> TextCompletionRequest {
    let options = format!(
        r#"{{"max_completion_tokens":8,"stream":{}}}"#,
        matches!(streaming, Streaming::On)
    );
    TextCompletionRequest {
        model: Some(String::from("mercury")),
        messages: Some(serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap()),
        api_key: Some(SecretString::from(String::from("fixture-key"))),
        api_base: Some(String::from("https://mock.test")),
        timeout: 1.0_f64,
        organization: None,
        optional_params: serde_json::from_str(&options).unwrap(),
        headers: None,
        acompletion: matches!(awaiting, Awaiting::Async),
    }
}

const CONFIGS: TextCompletionConfigs = TextCompletionConfigs {
    open_ai: transform_completion_request,
    fireworks_ai: transform_completion_request,
    together_ai: transform_completion_request,
    text_completion_inception: transform_completion_request,
};
