use std::sync::Arc;

use betterlite_ocr::ocr_input::OcrDocumentInput;

use super::UploadHandoff;
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::router_calls::audio_executors::{AudioExecutor, audio_executors};
use crate::app::inference::router_calls::image_executors::{ImageExecutor, image_executors};
use crate::app::inference::router_calls::ocr_executor::ocr_executors;
use crate::app::inference::router_calls::{CallExecutors, RouterCallsError};
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::skill_calls::Blobs;
use crate::app::inference::skill_calls::executors::skill_executors;
use crate::state::ServerState;

pub(crate) struct Uploads {
    pub(crate) skills: Arc<UploadHandoff<Blobs>>,
    pub(crate) ocr: Arc<UploadHandoff<OcrDocumentInput>>,
}

type UploadCalls = (Arc<AudioExecutor>, Arc<ImageExecutor>, Arc<Uploads>);

// the executors whose routes hand their files over through a handoff: audio, image edits, skill creates and OCR
pub(in crate::app::inference::router_calls) fn upload_calls(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    attempts: &Arc<AttemptLogging>,
    picker: Arc<ChatTarget>,
    executors: &mut CallExecutors,
) -> Result<UploadCalls, RouterCallsError> {
    let (audio, media) = audio_executors(state, seam, Arc::clone(&picker))?;
    executors.extend(media);
    let (images, image_calls) = image_executors(state, seam, attempts, picker)?;
    executors.extend(image_calls);
    let uploads = Arc::new(Uploads {
        skills: Arc::new(UploadHandoff::default()),
        ocr: Arc::new(UploadHandoff::default()),
    });
    executors.extend(skill_executors(state, &uploads.skills)?);
    executors.extend(ocr_executors(state, &uploads.ocr)?);
    Ok((audio, images, uploads))
}
