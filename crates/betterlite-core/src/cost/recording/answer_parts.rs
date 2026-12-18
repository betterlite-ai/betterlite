use betterlite_models::decisions::Json;
use betterlite_models::image_cost::ImageBilling;
use betterlite_models::tool_fees::billing::BuiltInToolParams;
use betterlite_models::tool_signals::error::ToolSignalError;
use betterlite_models::tool_signals::response::{OtherView, ToolBillingResponse};
use indexmap::IndexMap;
use serde::Deserialize as _;
use serde::de::DeserializeOwned;
use serde::de::value::{Error as ParseError, StrDeserializer};
use serde_json::Deserializer;
use std::num::TryFromIntError;

use super::CostRequest;
use super::identity::object_value;
use super::view::{self, JsonResponseError};
use crate::cost::context::CostResponse;
use crate::cost::prepare::{RerankUnits, ResponseView};
use crate::cost::special::request::TranscriptionDuration;
use crate::cost::usage::ResponseKind;
use crate::routes::CallType;

mod arguments;
mod media;
mod tests;
mod tools;

#[derive(Debug, thiserror::Error)]
pub enum AnswerPartsError {
    #[error("unknown call_type: {source}")]
    CallType {
        #[source]
        source: ParseError,
    },
    #[error("invalid answer field {field}")]
    Field { field: &'static str },
    #[error("could not encode an answer field: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("invalid {field}: {source}")]
    Decode {
        field: &'static str,
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
    #[error("too many returned images: {0}")]
    Count(#[from] TryFromIntError),
    #[error("invalid built-in tool parameters: {0}")]
    Tool(#[from] ToolSignalError),
}

pub fn answer_view(kind: ResponseKind, body: &Json) -> Result<ResponseView<'_>, JsonResponseError> {
    if kind == ResponseKind::Speech {
        return Ok(ResponseView::Other);
    }
    view::typed_body(kind, body)
}

pub struct AnswerParts<'answer> {
    call_type: CallType,
    cost_response: Option<CostResponse<'answer>>,
    image: Option<ImageBilling>,
    transcription: TranscriptionDuration,
    transcript: Option<media::TranscriptView<'answer>>,
    rerank: Option<RerankUnits>,
    tools: ToolBillingResponse,
    params: BuiltInToolParams,
}

impl<'answer> AnswerParts<'answer> {
    pub fn read(request: &CostRequest<'answer>) -> Result<Self, AnswerPartsError> {
        let call_type = CallType::deserialize(StrDeserializer::new(request.call_type))
            .map_err(|source| AnswerPartsError::CallType { source })?;
        let mut parts = Self {
            call_type,
            cost_response: view::cost_response(request.response),
            image: None,
            transcription: TranscriptionDuration::default(),
            transcript: None,
            rerank: None,
            tools: ToolBillingResponse::Other(OtherView { usage: None }),
            params: tools::parameters(request.standard_built_in_tools_params)?,
        };
        if let Some(fields) = request.body.and_then(object_value) {
            if let Some(CostResponse::Object { response_ms, .. }) = &mut parts.cost_response {
                *response_ms = fields.get("_response_ms");
            }
            match answer_kind(call_type) {
                ResponseKind::Image => parts.image = Some(media::image(fields)?),
                ResponseKind::Transcription => {
                    parts.transcription = media::duration(fields)?;
                    parts.transcript = media::transcript(fields, request.response)?;
                }
                ResponseKind::Rerank => parts.rerank = Some(media::rerank(fields)?),
                ResponseKind::Chat => parts.tools = tools::chat(fields)?,
                ResponseKind::Responses => parts.tools = tools::responses(fields)?,
                ResponseKind::ChatStream
                | ResponseKind::Embedding
                | ResponseKind::TextCompletion
                | ResponseKind::Speech
                | ResponseKind::SendMessage
                | ResponseKind::DecisionsIr
                | ResponseKind::DecisionsOpenAi
                | ResponseKind::Other => {}
            }
        }
        Ok(parts)
    }
}

fn field_as<Value: DeserializeOwned>(
    fields: &IndexMap<String, Json>,
    field: &'static str,
) -> Result<Option<Value>, AnswerPartsError> {
    let Some(value) = fields.get(field) else {
        return Ok(None);
    };
    let bytes = serde_json::to_vec(value)?;
    let mut decoder = Deserializer::from_slice(&bytes);
    serde_path_to_error::deserialize(&mut decoder)
        .map_err(|source| AnswerPartsError::Decode { field, source })
}

fn object<'body>(
    fields: &'body IndexMap<String, Json>,
    field: &'static str,
) -> Result<Option<&'body IndexMap<String, Json>>, AnswerPartsError> {
    fields
        .get(field)
        .filter(|value| !matches!(value, Json::Null))
        .map(|value| object_value(value).ok_or(AnswerPartsError::Field { field }))
        .transpose()
}

// Keep the remaining calls explicit so a new route must choose its response family.
macro_rules! other_calls {
    () => {
        CallType::Moderation
            | CallType::Amoderation
            | CallType::Search
            | CallType::Asearch
            | CallType::Decisions
            | CallType::Adecisions
            | CallType::Systemone
            | CallType::Asystemone
            | CallType::PrivateArealtime
            | CallType::PrivateAresponsesWebsocket
            | CallType::CreateBatch
            | CallType::AcreateBatch
            | CallType::AretrieveBatch
            | CallType::RetrieveBatch
            | CallType::AcancelBatch
            | CallType::CancelBatch
            | CallType::PassThroughEndpoint
            | CallType::AnthropicMessages
            | CallType::AanthropicMessages
            | CallType::GetAssistants
            | CallType::AgetAssistants
            | CallType::CreateAssistants
            | CallType::AcreateAssistants
            | CallType::DeleteAssistant
            | CallType::AdeleteAssistant
            | CallType::AcreateThread
            | CallType::CreateThread
            | CallType::AgetThread
            | CallType::GetThread
            | CallType::AAddMessage
            | CallType::AddMessage
            | CallType::AgetMessages
            | CallType::GetMessages
            | CallType::ArunThread
            | CallType::RunThread
            | CallType::ArunThreadStream
            | CallType::RunThreadStream
            | CallType::AfileRetrieve
            | CallType::FileRetrieve
            | CallType::AfileDelete
            | CallType::FileDelete
            | CallType::AfileList
            | CallType::FileList
            | CallType::AcreateFile
            | CallType::CreateFile
            | CallType::AfileContent
            | CallType::FileContent
            | CallType::CreateFineTuningJob
            | CallType::AcreateFineTuningJob
            | CallType::CreateVideo
            | CallType::AcreateVideo
            | CallType::VideoGeneration
            | CallType::AvideoGeneration
            | CallType::AvideoRetrieve
            | CallType::VideoRetrieve
            | CallType::AvideoContent
            | CallType::VideoContent
            | CallType::VideoRemix
            | CallType::AvideoRemix
            | CallType::VideoList
            | CallType::AvideoList
            | CallType::VideoRetrieveJob
            | CallType::AvideoRetrieveJob
            | CallType::VideoDelete
            | CallType::AvideoDelete
            | CallType::VideoCreateCharacter
            | CallType::AvideoCreateCharacter
            | CallType::VideoGetCharacter
            | CallType::AvideoGetCharacter
            | CallType::VideoEdit
            | CallType::AvideoEdit
            | CallType::VideoExtension
            | CallType::AvideoExtension
            | CallType::VectorStoreFileCreate
            | CallType::AvectorStoreFileCreate
            | CallType::VectorStoreFileList
            | CallType::AvectorStoreFileList
            | CallType::VectorStoreFileRetrieve
            | CallType::AvectorStoreFileRetrieve
            | CallType::VectorStoreFileContent
            | CallType::AvectorStoreFileContent
            | CallType::VectorStoreFileUpdate
            | CallType::AvectorStoreFileUpdate
            | CallType::VectorStoreFileDelete
            | CallType::AvectorStoreFileDelete
            | CallType::VectorStoreCreate
            | CallType::AvectorStoreCreate
            | CallType::VectorStoreSearch
            | CallType::AvectorStoreSearch
            | CallType::Ingest
            | CallType::Aingest
            | CallType::Query
            | CallType::Aquery
            | CallType::CreateInteraction
            | CallType::AcreateInteraction
            | CallType::CreateContainer
            | CallType::AcreateContainer
            | CallType::ListContainers
            | CallType::AlistContainers
            | CallType::RetrieveContainer
            | CallType::AretrieveContainer
            | CallType::DeleteContainer
            | CallType::AdeleteContainer
            | CallType::ListContainerFiles
            | CallType::AlistContainerFiles
            | CallType::UploadContainerFile
            | CallType::AuploadContainerFile
            | CallType::CreateSandbox
            | CallType::AcreateSandbox
            | CallType::DeleteSandbox
            | CallType::AdeleteSandbox
            | CallType::RunCode
            | CallType::ArunCode
            | CallType::CodeInterpreterTool
            | CallType::AcodeInterpreterTool
            | CallType::AcancelFineTuningJob
            | CallType::CancelFineTuningJob
            | CallType::AlistFineTuningJobs
            | CallType::ListFineTuningJobs
            | CallType::AretrieveFineTuningJob
            | CallType::RetrieveFineTuningJob
            | CallType::AlistInputItems
            | CallType::LlmPassthroughRoute
            | CallType::AllmPassthroughRoute
            | CallType::GenerateContent
            | CallType::AgenerateContent
            | CallType::GenerateContentStream
            | CallType::AgenerateContentStream
            | CallType::Ocr
            | CallType::Aocr
            | CallType::CallMcpTool
            | CallType::ListMcpTools
            | CallType::AsendMessage
            | CallType::SendMessage
            | CallType::AcreateSkill
    };
}

#[must_use]
pub const fn answer_kind(call_type: CallType) -> ResponseKind {
    match call_type {
        CallType::Completion | CallType::Acompletion => ResponseKind::Chat,
        CallType::TextCompletion | CallType::AtextCompletion => ResponseKind::TextCompletion,
        CallType::Embedding | CallType::Aembedding => ResponseKind::Embedding,
        CallType::ImageGeneration
        | CallType::AimageGeneration
        | CallType::ImageEdit
        | CallType::AimageEdit => ResponseKind::Image,
        CallType::Transcription | CallType::Atranscription => ResponseKind::Transcription,
        CallType::Speech | CallType::Aspeech => ResponseKind::Speech,
        CallType::Rerank | CallType::Arerank => ResponseKind::Rerank,
        CallType::Responses | CallType::Aresponses => ResponseKind::Responses,
        other_calls!() => ResponseKind::Other,
    }
}
