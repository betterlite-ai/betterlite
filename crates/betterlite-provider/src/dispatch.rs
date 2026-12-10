use crate::api::transcription_contract::TranscriptionContractError;

pub mod deepgram;
pub mod elevenlabs;
pub mod hosted_vllm;

// The contract trait has no field for a provider's message, so every refusal reports the same variant.
pub(super) const CONTRACT_FAILURE: TranscriptionContractError =
    TranscriptionContractError::MissingRequestTransform;
pub(super) const RESPONSE_FAILURE: TranscriptionContractError =
    TranscriptionContractError::UnexpectedResponseTransform;
