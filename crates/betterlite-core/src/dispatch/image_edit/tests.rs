#![cfg(test)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::image_generation::reply::{ImageGenerationReply, ImageUsage};

use crate::dispatch::Dispatch;
use crate::dispatch::error::DispatchError;
use crate::dispatch::tests::support::{
    MODEL_ID, RecordingLog, RecordingRules, Trace, context, deployment,
};
use crate::operation::image_edit::{ImageEditCall, ImageEditRequest, ImageEditResult};
use crate::operation::image_generation::ImageRouteFailure;
use crate::operation::{CallResult, Operation};

struct FakeEdit {
    trace: Trace,
}

#[async_trait]
impl ImageEditCall for FakeEdit {
    async fn edit(
        &self,
        _deployment: ChatDeployment,
        prompt: Option<&str>,
        _image: Option<&[ImageEditFile]>,
        _mask: Option<&[ImageEditFile]>,
        _options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        self.trace.push("edit");
        assert_eq!(prompt, Some("change"));
        Ok(ImageEditResult {
            reply: reply(),
            body: Json::Null,
        })
    }
}

fn reply() -> ImageGenerationReply {
    ImageGenerationReply {
        created: 1,
        data: Vec::new(),
        usage: ImageUsage::default(),
        background: None,
        quality: None,
        output_format: None,
        size: None,
    }
}

#[tokio::test]
async fn image_edit_dispatch_tests_behavior() {
    let trace = Trace::default();
    let dispatch = Arc::new(Dispatch::new(
        vec![deployment(MODEL_ID, Duration::from_mins(100))],
        Arc::new(RecordingRules::new(trace.clone(), None)),
        Arc::new(RecordingLog::new(trace.clone())),
    ));
    let request = ImageEditRequest {
        call_id: String::from("edit-1"),
        model_id: String::from(MODEL_ID),
        prompt: Some(String::from("change")),
        image: None,
        mask: None,
        options: ImageParams::new(),
        dispatch: Arc::clone(&dispatch),
        calls: Arc::new(FakeEdit {
            trace: trace.clone(),
        }),
    };
    let context = context(None, SystemTime::UNIX_EPOCH);
    let result = dispatch
        .execute(Operation::ImageEdit(request), &context)
        .await
        .expect("image edit call");
    let CallResult::ImageEdit(answer) = result else {
        panic!("an image edit call answers image edit");
    };
    assert_eq!(answer.reply.created, 1);
    assert_eq!(trace.steps(), ["edit", "success"]);
}

#[tokio::test]
async fn image_edit_dispatch_without_deployment_fails_before_the_port() {
    struct NeverCalled;
    #[async_trait]
    impl ImageEditCall for NeverCalled {
        async fn edit(
            &self,
            _deployment: ChatDeployment,
            _prompt: Option<&str>,
            _image: Option<&[ImageEditFile]>,
            _mask: Option<&[ImageEditFile]>,
            _options: &ImageParams,
        ) -> Result<ImageEditResult, ImageRouteFailure> {
            panic!("the port must not run without a deployment");
        }
    }
    let trace = Trace::default();
    let dispatch = Arc::new(Dispatch::new(
        Vec::new(),
        Arc::new(RecordingRules::new(trace.clone(), None)),
        Arc::new(RecordingLog::new(trace.clone())),
    ));
    let request = ImageEditRequest {
        call_id: String::from("edit-2"),
        model_id: String::from("missing"),
        prompt: None,
        image: None,
        mask: None,
        options: ImageParams::new(),
        dispatch: Arc::clone(&dispatch),
        calls: Arc::new(NeverCalled),
    };
    let context = context(None, SystemTime::UNIX_EPOCH);
    let error = dispatch
        .execute(Operation::ImageEdit(request), &context)
        .await
        .err()
        .expect("no deployment");
    assert!(matches!(error, DispatchError::MissingDeployment { .. }));
    assert_eq!(trace.steps(), ["failure"]);
}
