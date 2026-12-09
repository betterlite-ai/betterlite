#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_generation::reply::{ImageGenerationReply, ImageUsage};
use indexmap::IndexMap;

use crate::dispatch::error::DispatchError;
use crate::dispatch::tests::support::{
    MODEL_ID, RecordingLog, RecordingRules, Trace, context, deployment,
};
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::image_generation::{
    ImageGenerationCall, ImageGenerationRequest, ImageGenerationResult, ImageRouteFailure,
};
use crate::operation::{CallResult, Operation};

struct FakeGeneration {
    trace: Trace,
    seen: Arc<Mutex<Vec<String>>>,
}

impl FakeGeneration {
    fn new(trace: Trace) -> Self {
        Self {
            trace,
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl ImageGenerationCall for FakeGeneration {
    async fn generate(
        &self,
        call: ChatDeployment,
        prompt: &str,
        _optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        self.trace.push("generate");
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{}:{}", call.litellm_model, prompt));
        Ok(ImageGenerationResult {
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

fn request(
    calls: Arc<dyn ImageGenerationCall>,
    dispatch: &Arc<Dispatch>,
) -> ImageGenerationRequest {
    ImageGenerationRequest {
        call_id: String::from("img-1"),
        model_id: String::from(MODEL_ID),
        prompt: String::from("cat"),
        optional_params: IndexMap::new(),
        dispatch: Arc::clone(dispatch),
        calls,
    }
}

fn recording(trace: &Trace) -> Arc<Dispatch> {
    Arc::new(Dispatch::new(
        vec![deployment(MODEL_ID, Duration::from_mins(100))],
        Arc::new(RecordingRules::new(trace.clone(), None)),
        Arc::new(RecordingLog::new(trace.clone())),
    ))
}

#[tokio::test]
async fn image_generation_dispatch_tests_behavior() {
    let trace = Trace::default();
    let calls = Arc::new(FakeGeneration::new(trace.clone()));
    let dispatch = recording(&trace);
    let context = context(None, SystemTime::UNIX_EPOCH);
    let result = dispatch
        .execute(
            Operation::ImageGeneration(request(calls, &dispatch)),
            &context,
        )
        .await
        .expect("image generation call");
    let CallResult::ImageGeneration(answer) = result else {
        panic!("an image generation call answers image generation");
    };
    assert_eq!(answer.reply.created, 1);
    assert_eq!(trace.steps(), ["generate", "success"]);
}

#[tokio::test]
async fn image_generation_dispatch_failure_keeps_its_fields() {
    struct Failing;
    #[async_trait]
    impl ImageGenerationCall for Failing {
        async fn generate(
            &self,
            _call: ChatDeployment,
            _prompt: &str,
            _optional_params: &IndexMap<String, Json>,
        ) -> Result<ImageGenerationResult, ImageRouteFailure> {
            Err(ImageRouteFailure {
                status: 429,
                error_type: Some(String::from("throttling_error")),
                param: None,
                code: Some(String::from("429")),
                message: String::from("slow down"),
            })
        }
    }
    let dispatch = Arc::new(Dispatch::new(
        vec![deployment(MODEL_ID, Duration::from_mins(100))],
        Arc::new(NoRules),
        Arc::new(RecordingLog::new(Trace::default())),
    ));
    let context = context(None, SystemTime::UNIX_EPOCH);
    let error = dispatch
        .execute(
            Operation::ImageGeneration(request(Arc::new(Failing), &dispatch)),
            &context,
        )
        .await
        .err()
        .expect("the provider refused");
    let DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    } = error
    else {
        panic!("a provider failure is a rejected call");
    };
    assert_eq!(status, 429);
    assert_eq!(error_type, "throttling_error");
    assert_eq!(param, None);
    assert_eq!(code, "429");
    assert_eq!(message, "slow down");
}

#[tokio::test]
async fn image_generation_dispatch_without_deployment_fails_before_the_port() {
    let trace = Trace::default();
    let calls = Arc::new(FakeGeneration::new(trace.clone()));
    let dispatch = Arc::new(Dispatch::new(
        Vec::new(),
        Arc::new(RecordingRules::new(trace.clone(), None)),
        Arc::new(RecordingLog::new(trace.clone())),
    ));
    let context = context(None, SystemTime::UNIX_EPOCH);
    let error = dispatch
        .execute(
            Operation::ImageGeneration(request(calls, &dispatch)),
            &context,
        )
        .await
        .err()
        .expect("no deployment");
    assert!(matches!(error, DispatchError::MissingDeployment { .. }));
    assert_eq!(trace.steps(), ["failure"]);
}
