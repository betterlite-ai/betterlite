use super::native;
use crate::dispatch::Dispatch;
use crate::dispatch::error::DispatchError;
use crate::operation::{CallResult, Operation};
use crate::routes::CallType;
use betterlite_config::types::Config;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::api::batch_records::{CreateBatchRequest, WireDecodeLimits};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;
use std::time::SystemTime;
use uuid::Uuid;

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
            native::Action::Read(betterlite_openai::xai_files::FilesTarget::Collection) => {
                Self::ReadCollection
            }
            native::Action::Read(betterlite_openai::xai_files::FilesTarget::File(id)) => {
                Self::ReadFile(id.to_owned())
            }
            native::Action::Read(betterlite_openai::xai_files::FilesTarget::Content(id)) => {
                Self::ReadContent(id.to_owned())
            }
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
) -> std::result::Result<Result, DispatchError> {
    let request = Request {
        model_id: model_id.to_owned(),
        config: None,
        client: None,
        limits: None,
        action,
    };
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    match dispatch
        .execute(Operation::XaiMistralNative(request), &context)
        .await?
    {
        CallResult::XaiMistralNative(answer) => Ok(answer),
        _ => Err(DispatchError::NotBuilt {
            entry: "xai_mistral_native",
        }),
    }
}

pub async fn execute(
    dispatch: &Dispatch,
    request: Request,
) -> std::result::Result<Result, DispatchError> {
    let Request {
        model_id,
        config,
        client,
        limits,
        action,
    } = request;
    let config = config.as_ref();
    let client = client.as_ref();
    let limits = limits.as_ref();
    let output = match action {
        Action::Upload(data) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response =
                native::native_direct(dispatch, &model_id, native::Action::Upload(&data), &runtime)
                    .await
                    .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::Delete(id) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response =
                native::native_direct(dispatch, &model_id, native::Action::Delete(&id), &runtime)
                    .await
                    .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::RetrieveBatch(id) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response =
                native::native_direct(dispatch, &model_id, native::Action::Retrieve(&id), &runtime)
                    .await
                    .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::List(purpose) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response = native::native_direct(
                dispatch,
                &model_id,
                native::Action::List(purpose.as_deref()),
                &runtime,
            )
            .await
            .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::ReadFile(id) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response = native::native_direct(
                dispatch,
                &model_id,
                native::Action::Read(betterlite_openai::xai_files::FilesTarget::File(&id)),
                &runtime,
            )
            .await
            .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::ReadContent(id) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response = native::native_direct(
                dispatch,
                &model_id,
                native::Action::Read(betterlite_openai::xai_files::FilesTarget::Content(&id)),
                &runtime,
            )
            .await
            .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::ReadCollection => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response = native::native_direct(
                dispatch,
                &model_id,
                native::Action::Read(betterlite_openai::xai_files::FilesTarget::Collection),
                &runtime,
            )
            .await
            .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::CreateBatch(data) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response =
                native::native_direct(dispatch, &model_id, native::Action::Create(&data), &runtime)
                    .await
                    .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::CancelBatch(id) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response =
                native::native_direct(dispatch, &model_id, native::Action::Cancel(&id), &runtime)
                    .await
                    .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::ListBatches { after, limit } => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response = native::native_direct(
                dispatch,
                &model_id,
                native::Action::Batches(after.as_deref(), limit),
                &runtime,
            )
            .await
            .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::BatchResults(id) => {
            let config = config.ok_or_else(missing_native_context)?;
            let client = client.ok_or_else(missing_native_context)?;
            let limits = *limits.ok_or_else(missing_native_context)?;
            let runtime = native::Runtime {
                client,
                config,
                limits,
            };
            let response =
                native::native_direct(dispatch, &model_id, native::Action::Results(&id), &runtime)
                    .await
                    .map_err(dispatch_error)?;
            Result::Files(response)
        }
        Action::Ocr(kind) => {
            let registered = native::hooks::ocr_direct::<RegisteredOcr>(dispatch, &model_id, kind)
                .map_err(dispatch_error)?;
            let selected = match registered {
                RegisteredOcr::Ocr => CallType::Ocr,
                RegisteredOcr::Aocr => CallType::Aocr,
            };
            Result::Ocr(selected)
        }
        Action::RealtimeSession(session) => Result::RealtimeSession(
            native::hooks::xai_session_direct(dispatch, &model_id, session)
                .map_err(dispatch_error)?,
        ),
        Action::RealtimeEvent {
            mut normalizer,
            event,
        } => {
            let event =
                native::resources::xai_event_direct(dispatch, &model_id, &mut normalizer, event)
                    .map_err(dispatch_error)?;
            Result::RealtimeEvent { normalizer, event }
        }
    };
    Ok(output)
}

fn dispatch_error(error: native::NativeError) -> DispatchError {
    DispatchError::Rejected {
        status: 500,
        error_type: String::from("internal_server_error"),
        param: None,
        code: String::from("500"),
        message: error.to_string(),
    }
}

fn missing_native_context() -> DispatchError {
    DispatchError::Rejected {
        status: 500,
        error_type: String::from("internal_server_error"),
        param: None,
        code: String::from("500"),
        message: String::from("the native operation is missing its provider runtime"),
    }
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
