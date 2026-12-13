use super::NativeError;
use super::native;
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

pub async fn invoke(
    dispatch: &Dispatch,
    model_id: &str,
    action: Action,
) -> std::result::Result<Result, NativeError> {
    execute(
        dispatch,
        Request {
            model_id: model_id.to_owned(),
            config: None,
            client: None,
            limits: None,
            action,
        },
    )
    .await
}

// the provider runtime a direct action needs; the route builds it, and the in-process dispatcher passes none
struct RuntimeInputs<'call> {
    config: Option<&'call Config>,
    client: Option<&'call ProxiedClient>,
    limits: Option<&'call WireDecodeLimits>,
}

// every file and batch action reaches the native transport through the same runtime the route built
async fn files(
    dispatch: &Dispatch,
    model_id: &str,
    action: native::Action<'_>,
    inputs: RuntimeInputs<'_>,
) -> std::result::Result<Result, NativeError> {
    let runtime = native::Runtime {
        client: inputs.client.ok_or_else(missing_native_context)?,
        config: inputs.config.ok_or_else(missing_native_context)?,
        limits: *inputs.limits.ok_or_else(missing_native_context)?,
    };
    let response = native::native_direct(dispatch, model_id, action, &runtime).await?;
    Ok(Result::Files(response))
}

pub async fn execute(
    dispatch: &Dispatch,
    request: Request,
) -> std::result::Result<Result, NativeError> {
    let Request {
        model_id,
        config,
        client,
        limits,
        action,
    } = request;
    let inputs = RuntimeInputs {
        config: config.as_ref(),
        client: client.as_ref(),
        limits: limits.as_ref(),
    };
    let output = match action {
        Action::Upload(data) => {
            files(dispatch, &model_id, native::Action::Upload(&data), inputs).await?
        }
        Action::Delete(id) => {
            files(dispatch, &model_id, native::Action::Delete(&id), inputs).await?
        }
        Action::RetrieveBatch(id) => {
            files(dispatch, &model_id, native::Action::Retrieve(&id), inputs).await?
        }
        Action::List(purpose) => {
            files(
                dispatch,
                &model_id,
                native::Action::List(purpose.as_deref()),
                inputs,
            )
            .await?
        }
        Action::ReadFile(id) => {
            files(
                dispatch,
                &model_id,
                native::Action::Read(FilesTarget::File(&id)),
                inputs,
            )
            .await?
        }
        Action::ReadContent(id) => {
            files(
                dispatch,
                &model_id,
                native::Action::Read(FilesTarget::Content(&id)),
                inputs,
            )
            .await?
        }
        Action::ReadCollection => {
            files(
                dispatch,
                &model_id,
                native::Action::Read(FilesTarget::Collection),
                inputs,
            )
            .await?
        }
        Action::CreateBatch(data) => {
            files(dispatch, &model_id, native::Action::Create(&data), inputs).await?
        }
        Action::CancelBatch(id) => {
            files(dispatch, &model_id, native::Action::Cancel(&id), inputs).await?
        }
        Action::ListBatches { after, limit } => {
            files(
                dispatch,
                &model_id,
                native::Action::Batches(after.as_deref(), limit),
                inputs,
            )
            .await?
        }
        Action::BatchResults(id) => {
            files(dispatch, &model_id, native::Action::Results(&id), inputs).await?
        }
        Action::Ocr(kind) => {
            let registered = native::hooks::ocr_direct::<RegisteredOcr>(dispatch, &model_id, kind)?;
            let selected = match registered {
                RegisteredOcr::Ocr => CallType::Ocr,
                RegisteredOcr::Aocr => CallType::Aocr,
            };
            Result::Ocr(selected)
        }
        Action::RealtimeSession(session) => Result::RealtimeSession(
            native::hooks::xai_session_direct(dispatch, &model_id, session)?,
        ),
        Action::RealtimeEvent {
            mut normalizer,
            event,
        } => {
            let event =
                native::resources::xai_event_direct(dispatch, &model_id, &mut normalizer, event)?;
            Result::RealtimeEvent { normalizer, event }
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
