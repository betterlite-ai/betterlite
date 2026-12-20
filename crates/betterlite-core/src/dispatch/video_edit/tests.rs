#![cfg(test)]

use crate::api::bfl::edit::media::SuppliedMedia;
use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::types::{VideoCallArgs, VideoReply, VideoUpload};
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::video_edit::{Calls, Input, VideoEditRequest};
use crate::operation::{CallResult, Operation};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_models::decisions::Json;
use betterlite_openai::videos::VideoOptions;
use rstest::rstest;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

#[async_trait]
impl Calls for Recorder {
    async fn invoke(&self, input: Input<'_>) -> Result<VideoReply, VideoRouterError> {
        let (kind, prompt, id, kwargs) = match input {
            Input::Edit(call) => {
                assert_eq!(call.video, Some(&SuppliedMedia::Bytes(vec![9])));
                assert_eq!(call.custom_llm_provider, Some("openai"));
                assert_eq!(call.extra_headers.unwrap().get("a").unwrap(), "b");
                assert_eq!(call.extra_query.unwrap().get("q"), Some(&Json::Bool(true)));
                assert_eq!(call.extra_body.unwrap().get("skin"), Some(&Json::Null));
                assert_eq!(call.timeout, Some(Duration::from_millis(1500)));
                ("edit", call.prompt, call.video_id, call.kwargs)
            }
            Input::Extension(call) => {
                assert_eq!(call.seconds, "005");
                assert_eq!(call.custom_llm_provider, Some("openai"));
                assert_eq!(call.timeout, Some(Duration::from_millis(1500)));
                assert_eq!(call.extra_headers.unwrap().get("a").unwrap(), "b");
                assert_eq!(call.extra_query.unwrap().get("q"), Some(&Json::Bool(true)));
                assert_eq!(call.extra_body.unwrap().get("skin"), Some(&Json::Null));
                ("extension", call.prompt, call.video_id, call.kwargs)
            }
        };
        assert_eq!((prompt, id), ("paint", "v"));
        assert_eq!(kwargs.get("user"), Some(&Json::Text("u".to_owned())));
        assert_eq!(kwargs.get("litellm_logging_obj"), Some(&Json::Bool(true)));
        self.0.lock().unwrap().push(kind.to_owned());
        Ok(VideoReply::Json(serde_json::to_value(kwargs).unwrap()))
    }
}

fn arguments(kind: &str, model: Option<&str>) -> VideoCallArgs {
    let data = r#"{"prompt":"paint","video_id":"v","user":"u","custom_llm_provider":"openai","extra_headers":{"a":"b"},"extra_query":{"q":true},"extra_body":{"skin":null},"timeout":1.5,"litellm_logging_obj":true}"#;
    let mut fields = serde_json::from_str::<VideoOptions>(data).unwrap();
    if let Some(name) = model {
        fields.insert("model".to_owned(), JsonValue::from(name));
    }
    let mut uploads = Vec::new();
    if kind == "edit" {
        uploads.push(VideoUpload {
            field: "video".to_owned(),
            filename: "a.mp4".to_owned(),
            content_type: None,
            bytes: vec![9],
        });
    } else {
        fields.insert("seconds".to_owned(), JsonValue::from("005"));
    }
    VideoCallArgs {
        fields,
        uploads,
        specific_deployment: false,
    }
}

pub(in crate::dispatch) async fn exercise(kind: &str, model: Option<&str>) {
    let recorder = Arc::new(Recorder::default());
    let request = VideoEditRequest {
        args: arguments(kind, model),
        direct: Arc::<Recorder>::clone(&recorder),
        routing: None,
        user_model: Some("default".to_owned()),
        team: None,
        admin: false,
    };
    let op = if kind == "edit" {
        Operation::VideoEdit(request)
    } else {
        Operation::VideoExtension(request)
    };
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let reply = dispatch.execute(op, &context).await.unwrap();
    let (entry, body) = match reply {
        CallResult::VideoEdit(VideoReply::Json(value)) => ("edit", value),
        CallResult::VideoExtension(VideoReply::Json(value)) => ("extension", value),
        _other => panic!("expected a JSON video reply"),
    };
    assert_eq!(entry, kind);
    assert_eq!(body.get("model").and_then(JsonValue::as_str), model);
    assert_eq!(
        body.as_object().unwrap().len(),
        if model.is_some() { 3 } else { 2 }
    );
    assert_eq!(*recorder.0.lock().unwrap(), [kind]);
}

#[rstest]
#[case::no_model(None)]
#[case::model(Some("named"))]
#[tokio::test]
async fn video_entry_behavior(#[case] model: Option<&str>) {
    exercise("edit", model).await;
}
