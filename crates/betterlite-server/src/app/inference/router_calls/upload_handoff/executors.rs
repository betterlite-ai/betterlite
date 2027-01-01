use std::sync::Arc;

use betterlite_ocr::ocr_input::OcrDocumentInput;

use super::UploadHandoff;
use crate::app::inference::router_calls::ocr_executor::ocr_executors;
use crate::app::inference::router_calls::{CallExecutors, RouterCallsError};
use crate::app::inference::skill_calls::Blobs;
use crate::app::inference::skill_calls::executors::skill_executors;
use crate::state::ServerState;

// the files a skill create and an OCR document leave in the handoff for the router's executors, beside the image edit's
pub(crate) struct Uploads {
    pub(crate) skills: Arc<UploadHandoff<Blobs>>,
    pub(crate) ocr: Arc<UploadHandoff<OcrDocumentInput>>,
}

pub(in crate::app::inference::router_calls) fn upload_executors(
    state: &Arc<ServerState>,
    executors: &mut CallExecutors,
) -> Result<Arc<Uploads>, RouterCallsError> {
    let uploads = Arc::new(Uploads {
        skills: Arc::new(UploadHandoff::default()),
        ocr: Arc::new(UploadHandoff::default()),
    });
    executors.extend(skill_executors(state, &uploads.skills)?);
    executors.extend(ocr_executors(state, &uploads.ocr)?);
    Ok(uploads)
}
