use crate::api::transcription_contract::TranscriptionContractError;

pub mod deepgram;
pub mod elevenlabs;
pub mod hosted_vllm;

pub(super) const CONTRACT_FAILURE: TranscriptionContractError =
    TranscriptionContractError::MissingRequestTransform;
pub(super) const RESPONSE_FAILURE: TranscriptionContractError =
    TranscriptionContractError::UnexpectedResponseTransform;

mod tests;
