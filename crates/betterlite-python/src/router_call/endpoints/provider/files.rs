use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::files::{
    ClientArgs, ClientKind, FilesApi, FilesClient,
    error::FilesError,
    get_openai_client,
    records::{CreatePurpose, ExpiresAfter, FileCreate, FileUpload},
};
use betterlite_openai::image_edits::environment::{complete_url, validate_environment};
use betterlite_openai::image_generation::transport::ImageGenerationTransport as _;
use betterlite_sdk::call_files::CallFile;
use http::Method;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use std::time::Duration;

use super::{
    Answer, GenericError, GenericOutcome, Json, RequestMap, SessionState, convert,
    error::{self, EndpointError, internal, status},
};
use crate::images::{
    convert::{ImageCallWire, SettingsWire, fields::target},
    edit::{form, parts, reply},
    error::CallFailure,
    session::{ImageSession, call_setup},
};

#[derive(Deserialize)]
#[serde(untagged)]
enum Wire {
    Raw(String),
    Named {
        filename: String,
        content_type: Option<String>,
        data_base64: String,
    },
}

impl Wire {
    fn decode(self, default: &str) -> Result<CallFile, GenericError> {
        let (name, content_type, data) = match self {
            Self::Raw(bytes) => (default.to_owned(), None, bytes),
            Self::Named {
                filename,
                content_type,
                data_base64,
            } => (filename, content_type, data_base64),
        };
        let bytes = STANDARD.decode(data).map_err(EndpointError::from)?;
        Ok(CallFile {
            name,
            content_type,
            bytes,
        })
    }
}

#[derive(Deserialize)]
struct Expiry {
    seconds: i64,
}

#[derive(Deserialize)]
struct Upload {
    file: Wire,
    purpose: CreatePurpose,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    organization: Option<String>,
    max_retries: Option<u32>,
    timeout: Option<f64>,
    expires_after: Option<Expiry>,
    extra_headers: Option<IndexMap<String, String>>,
    extra_body: Option<IndexMap<String, String>>,
}

fn upload_client(
    data: &Upload,
    state: &SessionState,
    timeout: Option<Duration>,
) -> Result<FilesClient, GenericError> {
    let config = ClientArgs {
        api_key: data
            .api_key
            .clone()
            .or_else(|| state.defaults.api_keys.first().cloned()),
        api_base: data
            .api_base
            .clone()
            .or_else(|| state.defaults.api_bases.first().cloned()),
        organization: data
            .organization
            .clone()
            .or_else(|| state.defaults.organization.clone()),
        max_retries: data.max_retries,
        timeout,
    };
    let Some(ClientKind::Async(client)) = get_openai_client(config, None, true)
        .map_err(|source| EndpointError::Invalid(Box::new(source)))?
    else {
        return Err(status(
            Some(401),
            String::from("missing api_key for file creation"),
        ));
    };
    Ok(client)
}

pub(super) async fn upload(state: &SessionState, args: RequestMap) -> Answer {
    let data: Upload = convert(&args)?;
    let timeout = data
        .timeout
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|source| EndpointError::Invalid(Box::new(source)))?;
    let client = upload_client(&data, state, timeout)?;
    let api = FilesApi {
        transport: state.client.clone(),
        boundaries: state.executor.next_id,
    };
    let request = data.request(timeout)?;
    let result = api
        .create_file(&client, &request)
        .await
        .map_err(|failure| {
            if let FilesError::Status(details) = failure {
                GenericError::from(error::provider(*details, "", &state.redactor))
            } else {
                internal(failure)
            }
        })?;
    Ok(GenericOutcome::Json(convert(&result)?))
}

impl Upload {
    fn request(self, timeout: Option<Duration>) -> Result<FileCreate, GenericError> {
        let file = self.file.decode("file")?;
        Ok(FileCreate {
            file: FileUpload {
                filename: Some(file.name),
                content_type: file.content_type,
                data: file.bytes,
            },
            purpose: self.purpose,
            expires_after: self.expires_after.map(|expiry| ExpiresAfter {
                seconds: expiry.seconds,
            }),
            extra_headers: self.extra_headers.unwrap_or_default(),
            extra_body: self.extra_body.unwrap_or_default(),
            timeout,
        })
    }
}

fn images(args: &mut RequestMap) -> Result<Vec<(String, CallFile)>, GenericError> {
    let mut files = Vec::new();
    for key in ["image", "mask"] {
        let Some(value) = args.shift_remove(key) else {
            continue;
        };
        let values = if let Json::List(list) = value {
            list
        } else {
            vec![value]
        };
        for item in values {
            let wire: Wire = convert(&item)?;
            files.push((key.to_owned(), wire.decode(&format!("{key}.png"))?));
        }
    }
    Ok(files)
}

pub(super) async fn edit(
    state: &SessionState,
    session: &ImageSession,
    mut args: RequestMap,
) -> Answer {
    let files = images(&mut args)?;
    let call = ImageCallWire {
        arguments: args,
        settings: SettingsWire::default(),
    };
    let (model, provider) =
        target(&call.arguments).map_err(|source| EndpointError::Invalid(Box::new(source)))?;
    let failure = |error: CallFailure| status(error.status_code, error.message);
    let setup =
        call_setup(session, &call.arguments, &call.settings, &model, &provider).map_err(failure)?;
    let mut form = form(&call, &files, &model, &provider, &session.redactor).map_err(failure)?;
    for ((_, image), (_, given)) in form.files.iter_mut().zip(files) {
        if given.content_type.is_some() {
            image.content_type = given.content_type;
        }
    }
    let outbound = OutboundRequest {
        method: Method::POST,
        url: complete_url(&setup.credentials.api_base)
            .map_err(|source| EndpointError::Invalid(Box::new(source)))?,
        query: Vec::new(),
        headers: validate_environment(&setup.headers, &setup.credentials)
            .map_err(|source| EndpointError::Invalid(Box::new(source)))?,
        body: RequestBody::Multipart {
            boundary: (state.executor.next_id)().to_string(),
            parts: parts(&form.data, &form.files),
        },
        deadline: setup.timeout,
    };
    let response = state.client.generate(outbound).await.map_err(internal)?;
    if response.status >= 400 {
        return Err(error::upstream(&response, &model, &state.redactor));
    }
    let image = reply(&response, &model, &provider, &state.redactor).map_err(failure)?;
    Ok(GenericOutcome::Json(convert(&image)?))
}
