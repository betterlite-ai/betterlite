#![cfg(test)]
use super::{ImageMediaPort, RoutedEdit, RoutedGeneration};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use indexmap::IndexMap;
use rstest::rstest;
use std::sync::Arc;
use std::time::Duration;

use crate::dispatch::tests::support::deployment;
use crate::operation::image_edit::{ImageEditCall, ImageEditFiles, ImageEditResult};
use crate::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};

struct Media {
    handled: bool,
}

#[async_trait::async_trait]
impl ImageGenerationCall for Media {
    async fn generate(
        &self,
        _deployment: ChatDeployment,
        _prompt: &str,
        _optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        Err(ImageRouteFailure::plain(501, None, "media generate"))
    }
}

#[async_trait::async_trait]
impl ImageEditCall for Media {
    async fn edit(
        &self,
        _deployment: ChatDeployment,
        _prompt: Option<&str>,
        _files: ImageEditFiles<'_>,
        _options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        Err(ImageRouteFailure::plain(501, None, "media edit"))
    }
}

impl ImageMediaPort for Media {
    fn handles(&self, _deployment: &ChatDeployment) -> bool {
        self.handled
    }
}

struct Inner;

#[async_trait::async_trait]
impl ImageGenerationCall for Inner {
    async fn generate(
        &self,
        _deployment: ChatDeployment,
        _prompt: &str,
        _optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        Err(ImageRouteFailure::plain(502, None, "inner generate"))
    }
}

#[async_trait::async_trait]
impl ImageEditCall for Inner {
    async fn edit(
        &self,
        _deployment: ChatDeployment,
        _prompt: Option<&str>,
        _files: ImageEditFiles<'_>,
        _options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        Err(ImageRouteFailure::plain(502, None, "inner edit"))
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
        media: Arc::new(Media { handled }),
        inner: Arc::new(Inner),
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
        media: Arc::new(Media { handled }),
        inner: Arc::new(Inner),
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
