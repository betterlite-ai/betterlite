use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use indexmap::IndexMap;

use crate::operation::image_edit::{ImageEditCall, ImageEditFiles, ImageEditResult};
use crate::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};

mod tests;

// A provider media port shares the two call seams, so one binding serves both image routes.
pub trait ImageMediaPort: ImageGenerationCall + ImageEditCall {
    fn handles(&self, deployment: &ChatDeployment) -> bool;
}

pub(crate) struct RoutedGeneration {
    pub(crate) media: Arc<dyn ImageMediaPort>,
    pub(crate) inner: Arc<dyn ImageGenerationCall>,
}

#[async_trait]
impl ImageGenerationCall for RoutedGeneration {
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &IndexMap<String, Json>,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        if self.media.handles(&deployment) {
            return self
                .media
                .generate(deployment, prompt, optional_params)
                .await;
        }
        self.inner
            .generate(deployment, prompt, optional_params)
            .await
    }
}

pub(crate) struct RoutedEdit {
    pub(crate) media: Arc<dyn ImageMediaPort>,
    pub(crate) inner: Arc<dyn ImageEditCall>,
}

#[async_trait]
impl ImageEditCall for RoutedEdit {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        if self.media.handles(&deployment) {
            return self.media.edit(deployment, prompt, files, options).await;
        }
        self.inner.edit(deployment, prompt, files, options).await
    }
}
