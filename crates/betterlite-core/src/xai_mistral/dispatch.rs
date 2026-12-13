use super::NativeError;
use super::native;
use super::resources::xai_event;
use crate::dispatch::Dispatch;
use crate::dispatch::error::DispatchError;
use crate::routes::CallType;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::api::batch_records::{CreateBatchRequest, WireDecodeLimits};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_openai::xai_files::FilesTarget;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;

pub struct Request {
    pub model_id: String,
    pub config: Option<Config>,
    pub client: Option<ProxiedClient>,
    pub limits: Option<WireDecodeLimits>,
    pub action: Action,
}

impl Request {
    pub fn in_process(model_id: &str, action: Action) -> Self {
        Self {
            model_id: model_id.to_owned(),
            config: None,
            client: None,
            limits: None,
            action,
        }
    }
}

pub enum Action {
    Upload(FileUploadRequest),
    Delete(String),
    List(Option<String>),
    ReadFile(String),
    ReadContent(String),
    ReadCollection,
    CreateBatch(CreateBatchRequest),
    RetrieveBatch(String),
    CancelBatch(String),
    ListBatches {
        after: Option<String>,
        limit: Option<i64>,
    },
    BatchResults(String),
    Ocr(CallType),
    RealtimeSession(Json),
    RealtimeEvent {
        normalizer: XaiRealtimeNormalizer,
        event: Json,
    },
}

impl Action {
    pub fn from_native(action: native::Action<'_>) -> Self {
        match action {
            native::Action::Upload(data) => Self::Upload(data.clone()),
            native::Action::Delete(id) => Self::Delete(id.to_owned()),
            native::Action::List(purpose) => Self::List(purpose.map(str::to_owned)),
            native::Action::Read(FilesTarget::Collection) => Self::ReadCollection,
            native::Action::Read(FilesTarget::File(id)) => Self::ReadFile(id.to_owned()),
            native::Action::Read(FilesTarget::Content(id)) => Self::ReadContent(id.to_owned()),
            native::Action::Create(data) => Self::CreateBatch(data.clone()),
            native::Action::Retrieve(id) => Self::RetrieveBatch(id.to_owned()),
            native::Action::Cancel(id) => Self::CancelBatch(id.to_owned()),
            native::Action::Batches(after, limit) => Self::ListBatches {
                after: after.map(str::to_owned),
                limit,
            },
            native::Action::Results(id) => Self::BatchResults(id.to_owned()),
        }
    }
}

pub enum Result {
    Files(native::Response),
    Ocr(CallType),
    RealtimeSession(Json),
    RealtimeEvent {
        normalizer: XaiRealtimeNormalizer,
        event: Option<Json>,
    },
}

// the provider runtime a direct action needs; the route builds it, and the in-process dispatcher passes none
struct RuntimeInputs<'call> {
    config: Option<&'call Config>,
    client: Option<&'call ProxiedClient>,
    limits: Option<&'call WireDecodeLimits>,
}

// one dispatched call: where it goes, which model, and the runtime its action travels through
struct Entry<'call> {
    dispatch: &'call Dispatch,
    model_id: &'call str,
    inputs: RuntimeInputs<'call>,
}

impl Entry<'_> {
    // every file and batch action reaches the native transport through the same runtime the route built
    async fn run(&self, action: native::Action<'_>) -> std::result::Result<Result, NativeError> {
        let runtime = native::Runtime {
            client: self.inputs.client.ok_or_else(missing_native_context)?,
            config: self.inputs.config.ok_or_else(missing_native_context)?,
            limits: *self.inputs.limits.ok_or_else(missing_native_context)?,
        };
        let response =
            native::native_direct(self.dispatch, self.model_id, action, &runtime).await?;
        Ok(Result::Files(response))
    }
}

// the native action a file or batch request carries; OCR and realtime answer through their own arm
fn to_native(action: &Action) -> Option<native::Action<'_>> {
    match action {
        Action::Upload(data) => Some(native::Action::Upload(data)),
        Action::Delete(id) => Some(native::Action::Delete(id.as_str())),
        Action::List(purpose) => Some(native::Action::List(purpose.as_deref())),
        Action::ReadFile(id) => Some(native::Action::Read(FilesTarget::File(id.as_str()))),
        Action::ReadContent(id) => Some(native::Action::Read(FilesTarget::Content(id.as_str()))),
        Action::ReadCollection => Some(native::Action::Read(FilesTarget::Collection)),
        Action::CreateBatch(data) => Some(native::Action::Create(data)),
        Action::RetrieveBatch(id) => Some(native::Action::Retrieve(id.as_str())),
        Action::CancelBatch(id) => Some(native::Action::Cancel(id.as_str())),
        Action::ListBatches { after, limit } => {
            Some(native::Action::Batches(after.as_deref(), *limit))
        }
        Action::BatchResults(id) => Some(native::Action::Results(id.as_str())),
        Action::Ocr(_) | Action::RealtimeSession(_) | Action::RealtimeEvent { .. } => None,
    }
}

fn register(
    dispatch: &Dispatch,
    model_id: &str,
    kind: CallType,
) -> std::result::Result<CallType, NativeError> {
    let registered = native::hooks::ocr_direct::<RegisteredOcr>(dispatch, model_id, kind)?;
    let selected = match registered {
        RegisteredOcr::Ocr => CallType::Ocr,
        RegisteredOcr::Aocr => CallType::Aocr,
    };
    Ok(selected)
}

pub async fn execute(
    dispatch: &Dispatch,
    request: Request,
) -> std::result::Result<Result, NativeError> {
    let inputs = RuntimeInputs {
        config: request.config.as_ref(),
        client: request.client.as_ref(),
        limits: request.limits.as_ref(),
    };
    let entry = Entry {
        dispatch,
        model_id: &request.model_id,
        inputs,
    };
    let output = match request.action {
        Action::Ocr(kind) => Result::Ocr(register(entry.dispatch, entry.model_id, kind)?),
        Action::RealtimeSession(session) => {
            let session =
                native::hooks::xai_session(entry.dispatch, entry.model_id, session).await?;
            Result::RealtimeSession(session)
        }
        Action::RealtimeEvent {
            mut normalizer,
            event,
        } => {
            let event = xai_event(entry.dispatch, entry.model_id, &mut normalizer, event).await?;
            Result::RealtimeEvent { normalizer, event }
        }
        file => {
            let native_action = to_native(&file).ok_or(NativeError::Unsupported)?;
            entry.run(native_action).await?
        }
    };
    Ok(output)
}

impl From<NativeError> for DispatchError {
    fn from(error: NativeError) -> Self {
        let rejected = Self::Rejected {
            status: 500,
            error_type: String::from("internal_server_error"),
            param: None,
            code: String::from("500"),
            message: error.to_string(),
        };
        match error {
            NativeError::Dispatch(source) => source,
            NativeError::Unsupported
            | NativeError::Close(_)
            | NativeError::Url(_)
            | NativeError::Header(_)
            | NativeError::Encode(_)
            | NativeError::Transport(_)
            | NativeError::Realtime(_)
            | NativeError::Deployment(_)
            | NativeError::XaiOauth(_)
            | NativeError::XaiIdentity(_)
            | NativeError::XaiBatches(_)
            | NativeError::XaiFiles(_)
            | NativeError::MistralIdentity(_)
            | NativeError::MistralDecode(_)
            | NativeError::MistralFiles(_)
            | NativeError::MistralBatches(_) => rejected,
        }
    }
}

fn missing_native_context() -> NativeError {
    NativeError::Dispatch(DispatchError::Rejected {
        status: 500,
        error_type: String::from("internal_server_error"),
        param: None,
        code: String::from("500"),
        message: String::from("the native operation is missing its provider runtime"),
    })
}

#[derive(Clone, Copy)]
enum RegisteredOcr {
    Ocr,
    Aocr,
}

impl native::OcrTranslations for RegisteredOcr {
    const HANDLERS: [(CallType, Self); 2] =
        [(CallType::Ocr, Self::Ocr), (CallType::Aocr, Self::Aocr)];
}
