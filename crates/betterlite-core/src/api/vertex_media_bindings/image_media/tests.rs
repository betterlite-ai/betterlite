#![cfg(test)]
use super::{ImageMediaPort, RoutedEdit, RoutedGeneration};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use indexmap::IndexMap;
use rstest::rstest;
use std::sync::Arc;
use std::time::Duration;

use crate::dispatch::tests::support::{MODEL_ID, RecordingLog, Trace, context, deployment};
use crate::dispatch::{Dispatch, NoRules, error::DispatchError};
use crate::operation::Operation;
use crate::operation::image_edit::{ImageEditCall, ImageEditFiles, ImageEditResult};
use crate::operation::image_generation::{
    ImageGenerationCall, ImageGenerationRequest, ImageGenerationResult, ImageRouteFailure,
};

struct Backend {
    handled: bool,
    status: u16,
    label: &'static str,
}

#[async_trait::async_trait]
impl ImageGenerationCall for Backend {
    async fn generate(
        &self,
        _deployment: ChatDeployment,
        _prompt: &str,
        _optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        Err(ImageRouteFailure::plain(
            self.status,
            None,
            &format!("{} generate", self.label),
        ))
    }
}

#[async_trait::async_trait]
impl ImageEditCall for Backend {
    async fn edit(
        &self,
        _deployment: ChatDeployment,
        _prompt: Option<&str>,
        _files: ImageEditFiles<'_>,
        _options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        Err(ImageRouteFailure::plain(
            self.status,
            None,
            &format!("{} edit", self.label),
        ))
    }
}

impl ImageMediaPort for Backend {
    fn handles(&self, _deployment: &ChatDeployment) -> bool {
        self.handled
    }
}

fn fixture() -> ChatDeployment {
    deployment("dep-1", Duration::from_secs(8))
}

#[rstest]
#[case::handled(true, "media generate")]
#[case::fallback(false, "inner generate")]
#[tokio::test]
async fn generation_uses_media_or_inner(#[case] handled: bool, #[case] message: &str) {
    let routed = RoutedGeneration {
        media: Arc::new(Backend {
            handled,
            status: 501,
            label: "media",
        }),
        inner: Arc::new(Backend {
            handled: false,
            status: 502,
            label: "inner",
        }),
    };
    let failure = routed
        .generate(fixture(), "prompt", &IndexMap::new())
        .await
        .err()
        .unwrap();
    assert_eq!(failure.message, message);
}

#[rstest]
#[case::handled(true, "media edit")]
#[case::fallback(false, "inner edit")]
#[tokio::test]
async fn edit_uses_media_or_inner(#[case] handled: bool, #[case] message: &str) {
    let routed = RoutedEdit {
        media: Arc::new(Backend {
            handled,
            status: 501,
            label: "media",
        }),
        inner: Arc::new(Backend {
            handled: false,
            status: 502,
            label: "inner",
        }),
    };
    let files = ImageEditFiles {
        image: None,
        mask: None,
    };
    let failure = routed
        .edit(fixture(), None, files, &ImageParams::new())
        .await
        .err()
        .unwrap();
    assert_eq!(failure.message, message);
}

#[tokio::test]
async fn image_generation_dispatch_wires_media_port() {
    let trace = Trace::default();
    let deployment = deployment(MODEL_ID, Duration::from_secs(8));
    let model_id = deployment.model_id.clone();
    let dispatch = Arc::new(
        Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(RecordingLog::new(trace)),
        )
        .with_image_media(Arc::new(Backend {
            handled: true,
            status: 501,
            label: "media",
        })),
    );
    let request = ImageGenerationRequest {
        call_id: String::from("img-1"),
        model_id,
        prompt: String::from("garden"),
        optional_params: IndexMap::new(),
        dispatch: Arc::clone(&dispatch),
        calls: Arc::new(Backend {
            handled: false,
            status: 502,
            label: "inner",
        }),
    };
    let context = context(None, std::time::SystemTime::UNIX_EPOCH);
    let error = match dispatch
        .execute(Operation::ImageGeneration(request), &context)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("the selected image media port refuses the call"),
    };
    let DispatchError::Rejected { message, .. } = error else {
        panic!("the image media refusal maps to a rejected dispatch");
    };
    assert_eq!(message, "media generate");
}
