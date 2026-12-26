use async_trait::async_trait;
use betterlite_core::api::video_router_calls::types::{
    VideoCallArgs, VideoCallKind as Kind, VideoReply, VideoUpload,
};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::{
    multipart::MultipartPart,
    outbound::{OutboundRequest, RequestBody},
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::video_edits::character::transform_video_get_character_request as character_url; // ast-grep-ignore: no-long-names
use betterlite_openai::videos::{
    config::complete_url, content::content_request, create::create_response, list::list_response,
    remix::remix_response, segment::path_url, status::status_response,
};
use betterlite_sdk::router_video::executor::{VideoEntries, VideoEntry, video_executors};
use http::{HeaderMap, HeaderName, HeaderValue, Method, header::AUTHORIZATION};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    Executor, GenericError, Json, RequestMap, SessionState, Target, collect, convert,
    error::{self, EndpointError, internal, status},
};

struct Video {
    state: Arc<SessionState>,
    kind: Kind,
}

pub(super) fn routes(state: &Arc<SessionState>) -> Vec<(String, Executor)> {
    let entry = |kind| {
        Arc::new(Video {
            state: Arc::clone(state),
            kind,
        })
    };
    video_executors(VideoEntries {
        generation: entry(Kind::Generation),
        list: entry(Kind::List),
        status: entry(Kind::Status),
        content: entry(Kind::Content),
        remix: entry(Kind::Remix),
        create_character: entry(Kind::CreateCharacter),
        get_character: entry(Kind::GetCharacter),
        edit: entry(Kind::Edit),
        extension: entry(Kind::Extension),
    })
}

#[async_trait]
impl VideoEntry for Video {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        self.request(args).await.map_err(|error| error.class())
    }
}

#[derive(Deserialize)]
struct Options {
    video_id: Option<String>,
    character_id: Option<String>,
    variant: Option<String>,
    extra_body: Option<RequestMap>,
    extra_headers: Option<ExtraHeaders>,
}
type ExtraHeaders = BTreeMap<String, String>;

impl Video {
    async fn request(&self, args: VideoCallArgs) -> Result<VideoReply, GenericError> {
        let target: Target = convert(&args.fields)?;
        let deployment = target.resolve(&self.state)?;
        let model = deployment
            .litellm_model
            .strip_prefix("openai/")
            .unwrap_or(&deployment.litellm_model);
        let request = self.outbound(&deployment, model, args)?;
        let response = self
            .state
            .client
            .send_buffered(request)
            .await
            .map_err(internal)?;
        if response.status >= 400 {
            return Err(error::upstream(&response, model, &self.state.redactor));
        }
        answer(self.kind, model, response.body)
    }

    fn outbound(
        &self,
        deployment: &ChatDeployment,
        model: &str,
        args: VideoCallArgs,
    ) -> Result<OutboundRequest, GenericError> {
        let mut fields: RequestMap = convert(&args.fields)?;
        fields.insert("model".to_owned(), Json::Text(model.to_owned()));
        let options: Options = convert(&fields)?;
        let auth = deployment
            .credential()
            .ok_or_else(|| status(Some(401), "missing video api_key".to_owned()))?;
        let headers = headers(auth.expose_secret(), options.extra_headers.as_ref())?;
        let base = complete_url(Some(&deployment.api_base));
        let (method, url) = route(self.kind, &base, &options)?;
        let query = if self.kind == Kind::List {
            query_args(&mut fields)?
        } else {
            Vec::new()
        };
        let body = if method == Method::GET {
            RequestBody::Empty
        } else {
            self.body(&mut fields, options.extra_body, args.uploads)?
        };
        Ok(OutboundRequest {
            method,
            url: url
                .parse()
                .map_err(|source| EndpointError::Invalid(Box::new(source)))?,
            query,
            headers,
            body,
            deadline: deployment.timeout,
        })
    }
    fn body(
        &self,
        fields: &mut RequestMap,
        extra: Option<RequestMap>,
        uploads: Vec<VideoUpload>,
    ) -> Result<RequestBody, GenericError> {
        let names = body_fields(self.kind);
        let mut data = collect(fields, names);
        data.extend(extra.unwrap_or_default());
        if uploads.is_empty() && !matches!(self.kind, Kind::Generation | Kind::CreateCharacter) {
            let bytes = serde_json::to_vec(&data).map_err(EndpointError::from)?;
            return Ok(RequestBody::Json(bytes));
        }
        let mut parts = Vec::new();
        for (name, value) in data {
            let bytes = if let Json::Text(text) = value {
                text.into_bytes()
            } else {
                serde_json::to_vec(&value).map_err(EndpointError::from)?
            };
            parts.push(MultipartPart {
                name,
                file_name: None,
                content_type: None,
                data: bytes,
            });
        }
        for file in uploads {
            parts.push(MultipartPart {
                name: file.field,
                file_name: Some(file.filename),
                content_type: file.content_type,
                data: file.bytes,
            });
        }
        Ok(RequestBody::Multipart {
            boundary: (self.state.executor.next_id)().to_string(),
            parts,
        })
    }
}

fn route(kind: Kind, base: &str, options: &Options) -> Result<(Method, String), GenericError> {
    let id = || {
        options
            .video_id
            .as_deref()
            .ok_or_else(|| status(Some(400), "missing video_id".to_owned()))
    };
    let pair = match kind {
        Kind::Generation => (Method::POST, base.to_owned()),
        Kind::List => (Method::GET, base.to_owned()),
        Kind::Status => (Method::GET, path_url(id()?, base, "").map_err(internal)?),
        Kind::Content => {
            let (url, _params) =
                content_request(id()?, base, options.variant.as_deref()).map_err(internal)?;
            (Method::GET, url)
        }
        Kind::Remix => (
            Method::POST,
            path_url(id()?, base, "/remix").map_err(internal)?,
        ),
        Kind::CreateCharacter => (Method::POST, format!("{base}/characters")),
        Kind::GetCharacter => {
            let character = options
                .character_id
                .as_deref()
                .ok_or_else(|| status(Some(400), "missing character_id".to_owned()))?;
            let url = character_url(character, base).map_err(internal)?;
            (Method::GET, url)
        }
        Kind::Edit => (Method::POST, format!("{base}/edits")),
        Kind::Extension => (Method::POST, format!("{base}/extensions")),
    };
    Ok(pair)
}

fn query_args(fields: &mut RequestMap) -> Result<Vec<(String, String)>, GenericError> {
    let mut query = Vec::new();
    for (name, value) in collect(fields, &["limit", "after", "order"]) {
        let text = if let Json::Text(text) = value {
            text
        } else {
            serde_json::to_string(&value).map_err(EndpointError::from)?
        };
        query.push((name, text));
    }
    Ok(query)
}

fn headers(auth: &str, extra: Option<&ExtraHeaders>) -> Result<HeaderMap, GenericError> {
    let mut map = HeaderMap::new();
    let mut value = HeaderValue::from_str(auth).map_err(internal)?;
    value.set_sensitive(true);
    map.insert(AUTHORIZATION, value);
    if let Some(fields) = extra {
        for (key, text) in fields {
            let name = HeaderName::from_bytes(key.as_bytes()).map_err(internal)?;
            map.insert(name, HeaderValue::from_str(text).map_err(internal)?);
        }
    }
    Ok(map)
}

fn answer(kind: Kind, model: &str, body: Vec<u8>) -> Result<VideoReply, GenericError> {
    let provider = Some("openai");
    let value = match kind {
        Kind::Content => return Ok(VideoReply::Bytes(body)),
        Kind::Generation => convert(&create_response(model, &body, provider).map_err(internal)?)?,
        Kind::Status => convert(&status_response(&body, provider).map_err(internal)?)?,
        Kind::Remix => convert(&remix_response(&body, provider).map_err(internal)?)?,
        Kind::List => convert(&list_response(&body, provider).map_err(internal)?)?,
        Kind::Edit | Kind::Extension | Kind::CreateCharacter | Kind::GetCharacter => {
            serde_json::from_slice(&body).map_err(EndpointError::from)?
        }
    };
    Ok(VideoReply::Json(value))
}

fn body_fields(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Generation => &[
            "model",
            "prompt",
            "seconds",
            "size",
            "user",
            "characters",
            "input_reference",
        ],
        Kind::CreateCharacter => &["name"],
        Kind::Edit | Kind::Extension => &["prompt", "video_id", "seconds"],
        Kind::Remix => &["prompt"],
        Kind::Content | Kind::Status | Kind::GetCharacter | Kind::List => &[],
    }
}
