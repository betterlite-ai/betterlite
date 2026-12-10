use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::image_generation::reply::ImageGenerationReply;

use crate::dispatch::Dispatch;
use crate::operation::image_generation::ImageRouteFailure;

pub struct ImageEditRequest {
    pub call_id: String,
    pub model_id: String,
    pub prompt: Option<String>,
    // the uploads stay typed byte buffers beside the JSON options, since Python's data dict holds open files
    pub image: Option<Vec<ImageEditFile>>,
    pub mask: Option<Vec<ImageEditFile>>,
    pub options: ImageParams,
    pub dispatch: Arc<Dispatch>,
    pub calls: Arc<dyn ImageEditCall>,
}

// the two uploaded file lists one edit call forwards
pub struct ImageEditFiles<'call> {
    pub image: Option<&'call [ImageEditFile]>,
    pub mask: Option<&'call [ImageEditFile]>,
}

#[async_trait]
pub trait ImageEditCall: Send + Sync {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure>;
}

pub struct ImageEditResult {
    pub reply: ImageGenerationReply,
    pub body: Json,
}
