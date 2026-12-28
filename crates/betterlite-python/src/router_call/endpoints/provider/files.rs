use super::{
    Answer, GenericError, GenericOutcome, Json, RequestMap, SessionState, convert,
    error::{self, EndpointError, internal, status},
    fields::take_text_map,
    media,
};
use crate::images::{
    convert::{ImageCallWire, SettingsWire, fields::target},
    edit::{form, parts, reply},
    error::CallFailure,
    session::{ImageSession, call_setup},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_http::proxy::{
    UpstreamResponse,
    outbound::{OutboundRequest, RequestBody},
};
use betterlite_openai::files::{
    ClientArgs, ClientKind, FilesClient,
    error::StatusError,
    get_openai_client,
    records::{
        CreatePurpose, ExpiresAfter, FileCreate, FileObject, FileUpload, decode_file_object,
    },
};
use betterlite_openai::image_edits::environment::{complete_url, validate_environment};
use betterlite_openai::image_generation::transport::ImageGenerationTransport as _;
use betterlite_sdk::call_files::CallFile;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use http::Method;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use std::time::Duration;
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
        let bytes = STANDARD.decode(data).map_err(EndpointError::Invalid)?;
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
    #[serde(default)]
    passthrough: bool,
    custom_llm_provider: Option<String>,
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
    let built = get_openai_client(config, None, true).map_err(EndpointError::Invalid)?;
    let Some(ClientKind::Async(client)) = built else {
        return Err(status(
            Some(401),
            String::from("missing api_key for file creation"),
        ));
    };
    Ok(client)
}
pub(super) async fn upload(state: &SessionState, mut args: RequestMap) -> Answer {
    let extra_headers = take_text_map(&mut args, "extra_headers")?;
    let data: Upload = convert(&args)?;
    data.check_provider()?;
    let parsed_timeout = data.timeout.map(Duration::try_from_secs_f64).transpose();
    let timeout = parsed_timeout.map_err(EndpointError::Invalid)?;
    let client = upload_client(&data, state, timeout)?;
    let request = data.request(timeout, extra_headers.into_iter().collect())?;
    let boundary = (state.executor.next_id)().simple().to_string();
    let outbound = client
        .create_request(&request, boundary)
        .map_err(internal)?;
    let reply = state
        .client
        .send_buffered(outbound)
        .await
        .map_err(internal)?;
    if !(200..300).contains(&reply.status) {
        let details = StatusError::from_response(reply.status, &reply.body);
        let headers = ResponseHeaders::from(&reply.headers);
        return Err(error::provider_status(
            details,
            "",
            &state.redactor,
            Some(headers),
        ));
    }
    let result: FileObject = decode_file_object(reply.status, &reply.body).map_err(internal)?;
    Ok(GenericOutcome::Json(convert(&result)?))
}
impl Upload {
    fn check_provider(&self) -> Result<(), GenericError> {
        let vertex = self.custom_llm_provider.as_deref() == Some("vertex_ai");
        if self.passthrough && (!vertex || self.purpose != CreatePurpose::Batch) {
            return Err(status(
                Some(400),
                String::from("passthrough requires a vertex_ai batch"),
            ));
        }
        if vertex {
            return Err(GenericError::UnknownCallType(
                "vertex_ai.acreate_file".to_owned(),
            ));
        }
        Ok(())
    }

    fn request(
        self,
        timeout: Option<Duration>,
        extra_headers: IndexMap<String, String>,
    ) -> Result<FileCreate, GenericError> {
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
            extra_headers,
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
    let (model, provider) = target(&call.arguments).map_err(EndpointError::Invalid)?;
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
        url: complete_url(&setup.credentials.api_base).map_err(EndpointError::Invalid)?,
        query: Vec::new(),
        headers: validate_environment(&setup.headers, &setup.credentials)
            .map_err(EndpointError::Invalid)?,
        body: RequestBody::Multipart {
            boundary: (state.executor.next_id)().to_string(),
            parts: parts(&form.data, &form.files),
        },
        deadline: setup.timeout,
    };
    let response = send_edit(state, outbound, &model).await?;
    let image = reply(&response, &model, &provider, &state.redactor).map_err(failure)?;
    Ok(GenericOutcome::Json(media::stamp(
        convert(&image)?,
        &response.headers,
    )))
}
async fn send_edit(
    state: &SessionState,
    outbound: OutboundRequest,
    model: &str,
) -> Result<UpstreamResponse, GenericError> {
    let response = state
        .client
        .generate(outbound)
        .await
        .map_err(error::transport)?;
    if response.status >= 400 {
        return Err(error::upstream(&response, model, &state.redactor));
    }
    Ok(response)
}
