use super::ChatDeployment;
use super::NativeError;
use super::native;
use super::resources::xai_event;
use crate::dispatch::Dispatch;
use crate::dispatch::error::DispatchError;
use crate::routes::CallType;
use betterlite_config::types::Config;
use betterlite_context::call_context::CallContext;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::api::batch_records::{CreateBatchRequest, WireDecodeLimits};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_files::FilesTarget;
use betterlite_openai::xai_identity::error::XaiIdentityError;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;
use betterlite_openai::xai_tokens::error::XaiOauthError;
use std::fmt;
use std::result::Result as StdResult;

pub struct Request {
    pub call_id: String,
    pub model_id: String,
    pub config: Option<Config>,
    pub client: Option<ProxiedClient>,
    pub limits: Option<WireDecodeLimits>,
    // the route's realtime session state; an event carries it in and gets it back in the answer
    pub normalizer: Option<XaiRealtimeNormalizer>,
    pub action: Action,
}

#[derive(Clone, strum::IntoStaticStr)]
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
        event: Json,
    },
}

impl fmt::Debug for Action {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(<&str>::from(self))
    }
}

pub enum Result {
    Files(native::Response),
    Ocr(CallType),
    RealtimeSession(Json),
    RealtimeEvent {
        normalizer: XaiRealtimeNormalizer,
        event: Option<Json>,
        // a realtime connection the normalizer closed, with the close code the client receives
        close: Option<u16>,
    },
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
) -> StdResult<CallType, NativeError> {
    let registered = native::hooks::ocr_direct::<RegisteredOcr>(dispatch, model_id, kind)?;
    let selected = match registered {
        RegisteredOcr::Ocr => CallType::Ocr,
        RegisteredOcr::Aocr => CallType::Aocr,
    };
    Ok(selected)
}

// the caller's deadline bounds the deployment timeout every native HTTP operation travels with
pub async fn execute<Metadata, Client>(
    dispatch: &Dispatch,
    request: Request,
    context: &CallContext<'_, Metadata, Client>,
) -> StdResult<Result, NativeError>
where
    Metadata: Sync,
    Client: Sync,
{
    let target = dispatch
        .bounded_deployment(&request.model_id, &request.call_id, context)
        .map_err(NativeError::from)?;
    execute_action(dispatch, &target, request).await
}

async fn execute_action(
    dispatch: &Dispatch,
    target: &ChatDeployment,
    request: Request,
) -> StdResult<Result, NativeError> {
    let client = request.client.as_ref();
    let config = request.config.as_ref();
    let limits = request.limits.as_ref();
    match request.action {
        Action::Ocr(kind) => Ok(Result::Ocr(register(dispatch, &request.model_id, kind)?)),
        Action::RealtimeSession(session) => Ok(Result::RealtimeSession(
            native::hooks::xai_session(dispatch, &request.model_id, session)?,
        )),
        Action::RealtimeEvent { event } => {
            let normalizer = request
                .normalizer
                .ok_or_else(|| missing_state(REALTIME_STATE_MISSING))?;
            realtime_event(dispatch, &request.model_id, normalizer, event).await
        }
        file @ (Action::Upload(_)
        | Action::Delete(_)
        | Action::List(_)
        | Action::ReadFile(_)
        | Action::ReadContent(_)
        | Action::ReadCollection
        | Action::CreateBatch(_)
        | Action::RetrieveBatch(_)
        | Action::CancelBatch(_)
        | Action::ListBatches { .. }
        | Action::BatchResults(_)) => {
            let runtime = native::Runtime {
                client: required(client)?,
                config: required(config)?,
                limits: *required(limits)?,
            };
            let action = to_native(&file).ok_or(NativeError::Unsupported)?;
            Ok(Result::Files(
                native::native_direct(target, action, &runtime).await?,
            ))
        }
    }
}

// the route supplies the runtime every native operation travels with, and a missing piece is its wiring gap
fn required<T>(value: Option<&T>) -> StdResult<&T, NativeError> {
    let Some(found) = value else {
        return Err(missing_state(NATIVE_RUNTIME_MISSING));
    };
    Ok(found)
}

// a cache-limit close is the realtime answer, not a rejection: the route relays its code to the client
async fn realtime_event(
    dispatch: &Dispatch,
    model_id: &str,
    mut normalizer: XaiRealtimeNormalizer,
    event: Json,
) -> StdResult<Result, NativeError> {
    match xai_event(dispatch, model_id, &mut normalizer, event).await {
        Ok(forwarded) => Ok(Result::RealtimeEvent {
            normalizer,
            event: forwarded,
            close: None,
        }),
        Err(NativeError::Close(close)) => Ok(Result::RealtimeEvent {
            normalizer,
            event: None,
            close: Some(close),
        }),
        Err(error) => Err(error),
    }
}

impl From<NativeError> for DispatchError {
    fn from(error: NativeError) -> Self {
        let status = native_status(&error).unwrap_or(500);
        let rejected = Self::Rejected {
            status,
            error_type: openai_error_type_for(status).to_owned(),
            param: None,
            code: status.to_string(),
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

// LiteLLM's http_handler raises Timeout for a transport timeout, and Timeout carries status 408 (exceptions.py L374)
fn timeout_status(source: &TransportError) -> Option<u16> {
    matches!(
        source,
        TransportError::ConnectTimeout(_) | TransportError::Deadline(_)
    )
    .then_some(408)
}

fn batch_status(error: &XaiBatchesError) -> Option<u16> {
    if let XaiBatchesError::Transport { source } = error {
        return timeout_status(source);
    }
    error.status_code()
}

// the HTTP status a typed provider error carries; a local failure has none and becomes a 500
fn native_status(error: &NativeError) -> Option<u16> {
    match error {
        NativeError::XaiBatches(source) => batch_status(source),
        NativeError::XaiFiles(source) => source.status_code(),
        NativeError::MistralFiles(source) => source.status_code(),
        NativeError::MistralBatches(source) => source.status_code(),
        NativeError::XaiIdentity(XaiIdentityError::Status { status, .. })
        | NativeError::XaiOauth(XaiOauthError::Status { status, .. }) => Some(*status),
        NativeError::Transport(source)
        | NativeError::XaiOauth(XaiOauthError::Transport { source, .. }) => timeout_status(source),
        NativeError::Dispatch(_)
        | NativeError::Unsupported
        | NativeError::Close(_)
        | NativeError::Url(_)
        | NativeError::Header(_)
        | NativeError::Encode(_)
        | NativeError::Realtime(_)
        | NativeError::Deployment(_)
        | NativeError::XaiIdentity(_)
        | NativeError::XaiOauth(_)
        | NativeError::MistralIdentity(_)
        | NativeError::MistralDecode(_) => None,
    }
}

const REALTIME_STATE_MISSING: &str = "the realtime event is missing its normalizer";
const NATIVE_RUNTIME_MISSING: &str = "the native operation is missing its provider runtime";

// the route dropped the state it owes the dispatcher, so the caller sees an internal wiring gap
fn missing_state(message: &str) -> NativeError {
    NativeError::Dispatch(DispatchError::Rejected {
        status: 500,
        error_type: String::from("internal_server_error"),
        param: None,
        code: String::from("500"),
        message: message.to_owned(),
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
