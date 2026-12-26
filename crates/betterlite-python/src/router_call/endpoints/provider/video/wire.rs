use super::super::fields::{
    argument, opt_i64, opt_text, query_pairs, reject_remaining, require_text, take_map,
    take_text_map,
};
use super::super::{
    SessionState, Target, convert,
    error::{EndpointError, internal},
};
use super::{check_provider, choose, field_parts, headers, json_body, media_part};
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::api::video_router_calls::types::{VideoCallKind as Kind, VideoUpload};
use betterlite_http::proxy::multipart::MultipartPart as HttpPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::video_edits::character::CharacterPart;
use betterlite_openai::video_edits::character::transform_video_create_character_request as create_character_request; // ast-grep-ignore: no-long-names
use betterlite_openai::video_edits::character::transform_video_get_character_request as get_character_request; // ast-grep-ignore: no-long-names
use betterlite_openai::video_edits::edit::{
    VideoEditRequest, transform_video_edit_request as edit_request,
};
use betterlite_openai::video_edits::extension::VideoExtensionRequest;
use betterlite_openai::video_edits::extension::transform_video_extension_request as extension_request; // ast-grep-ignore: no-long-names
use betterlite_openai::videos::VideoOptions;
use betterlite_openai::videos::config::complete_url;
use betterlite_openai::videos::content::content_request;
use betterlite_openai::videos::create::{VideoCreate, create_request};
use betterlite_openai::videos::list::list_request;
use betterlite_openai::videos::remix::remix_request;
use betterlite_openai::videos::segment::path_url;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use http::{HeaderMap, Method};
use std::time::Duration;
struct Build<'ctx> {
    fields: &'ctx mut RequestMap,
    upload: Option<VideoUpload>,
    base: &'ctx str,
    extra_query: Option<RequestMap>,
    extra_body: Option<RequestMap>,
    boundary: String,
    model: &'ctx str,
}
type Built = (Method, String, Vec<(String, String)>, RequestBody);
type WireResult<T> = Result<T, GenericError>;
pub(super) fn prepare(
    kind: Kind,
    state: &SessionState,
    mut fields: RequestMap,
    custom: Option<&str>,
    upload: Option<VideoUpload>,
) -> WireResult<(OutboundRequest, String, String)> {
    let (provider, model, base, request_headers, timeout) =
        resolve_call(kind, state, &mut fields, custom)?;
    let extra_query = take_map(&mut fields, "extra_query")?;
    let extra_body = take_map(&mut fields, "extra_body")?;
    for key in "client _file_encoding specific_deployment original_generic_function model api_base api_key timeout organization model_info".split_whitespace() {
        fields.shift_remove(key);
    }
    let context = Build {
        fields: &mut fields,
        upload,
        base: &base,
        extra_query,
        extra_body,
        boundary: (state.executor.next_id)().to_string(),
        model: &model,
    };
    let (method, url, query, body) = build(kind, context)?;
    reject_remaining(&fields)?;
    Ok((
        OutboundRequest {
            method,
            url: url.parse().map_err(EndpointError::from)?,
            query,
            headers: request_headers,
            body,
            deadline: timeout,
        },
        provider,
        model,
    ))
}
fn resolve_call(
    kind: Kind,
    state: &SessionState,
    fields: &mut RequestMap,
    custom: Option<&str>,
) -> WireResult<(String, String, String, HeaderMap, Duration)> {
    let (provider, model) = choose(kind, fields, custom)?;
    check_provider(kind, &provider, &model)?;
    let mut target: Target = convert(fields)?;
    let explicit_key = target.api_key.clone();
    if !model.is_empty() {
        target.model = Some(format!("openai/{model}"));
    }
    let deployment = target.resolve(state)?;
    let base = complete_url(Some(deployment.api_base.as_str()));
    let extra_headers = take_text_map(fields, "extra_headers")?;
    let request_headers = headers(state, explicit_key, extra_headers)?;
    let wire_model = Some(model)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| String::from("omni-moderation-latest"));
    Ok((
        provider,
        wire_model,
        base,
        request_headers,
        deployment.timeout,
    ))
}
fn build(kind: Kind, context: Build<'_>) -> WireResult<Built> {
    match kind {
        Kind::Generation => generation(context),
        Kind::List => list(context),
        Kind::Status => status_request(context),
        Kind::Content => content(context),
        Kind::Remix => remix(context),
        Kind::CreateCharacter => create_character(context),
        Kind::GetCharacter => get_character(context),
        Kind::Edit => edit(context),
        Kind::Extension => extension(context),
    }
}
fn generation(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let reference_file = context
        .upload
        .take()
        .filter(|file| file.field == "input_reference");
    let fields = &mut *context.fields;
    let prompt = require_text(fields, "prompt")?;
    let seconds = opt_text(fields, "seconds")?;
    let reference_text = opt_text(fields, "input_reference")?;
    let mut options_fields = fields.clone();
    if let Some(duration) = seconds {
        options_fields.insert(String::from("seconds"), Json::Text(duration));
    }
    if let Some(overrides) = context.extra_body.take() {
        options_fields.extend(overrides);
    }
    options_fields.retain(|key, _value| !is_litellm_owned_kwarg(key));
    fields.retain(|key, _| !matches!(key.as_str(), "size" | "user" | "characters"));
    let options: VideoCreate = convert(&options_fields)?;
    let reference = match (&reference_file, reference_text.as_deref()) {
        (Some(file), _) => Some(MediaBody::Bytes(&file.bytes)),
        (None, Some(text)) => Some(MediaBody::Text(text)),
        (None, None) => None,
    };
    let form = create_request(context.model, &prompt, context.base, &options, reference);
    let mut parts = field_parts(&form.fields)?;
    for part in form.files {
        parts.push(media_part(part, reference_file.as_ref())?);
    }
    Ok((
        Method::POST,
        context.base.to_owned(),
        query,
        RequestBody::Multipart {
            boundary: context.boundary,
            parts,
        },
    ))
}
fn list(mut context: Build<'_>) -> WireResult<Built> {
    let extra_option = context.extra_query.take().unwrap_or_default();
    let extra: VideoOptions = convert(&extra_option)?;
    let fields = &mut *context.fields;
    let after = opt_text(fields, "after")?;
    let limit = opt_i64(fields, "limit")?;
    let order = opt_text(fields, "order")?;
    let _user = opt_text(fields, "user")?;
    let (url, params) = list_request(
        context.base,
        after.as_deref(),
        limit,
        order.as_deref(),
        &extra,
    );
    let request_map: RequestMap = convert(&params)?;
    let query = query_pairs(Some(request_map))?;
    Ok((Method::GET, url, query, RequestBody::Empty))
}
fn status_request(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let video_id = require_text(&mut *context.fields, "video_id")?;
    let url = path_url(&video_id, context.base, "").map_err(internal)?;
    Ok((Method::GET, url, query, RequestBody::Empty))
}
fn content(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let fields = &mut *context.fields;
    let video_id = require_text(fields, "video_id")?;
    let variant = opt_text(fields, "variant")?;
    let (url, _params) =
        content_request(&video_id, context.base, variant.as_deref()).map_err(internal)?;
    Ok((Method::GET, url, query, RequestBody::Empty))
}
fn remix(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let body = context.extra_body.take().unwrap_or_default();
    let fields = &mut *context.fields;
    let video_id = require_text(fields, "video_id")?;
    let prompt = require_text(fields, "prompt")?;
    let _user = opt_text(fields, "user")?;
    let extra: VideoOptions = convert(&body)?;
    let (url, data) = remix_request(&video_id, &prompt, context.base, &extra).map_err(internal)?;
    Ok((Method::POST, url, query, json_body(&data)?))
}
fn create_character(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let upload = context.upload.take().filter(|file| file.field == "video");
    let fields = &mut *context.fields;
    let name = require_text(fields, "name")?;
    let video_text = opt_text(fields, "video")?;
    let (media, given) = match (&upload, video_text.as_deref()) {
        (Some(file), _) => (MediaBody::Bytes(&file.bytes), upload.as_ref()),
        (None, Some(text)) => (MediaBody::Text(text), None),
        (None, None) => return Err(argument("video", "a file reference")),
    };
    let form = create_character_request(&name, media, context.base);
    let mut parts = Vec::with_capacity(form.files.len());
    for part in form.files {
        parts.push(match part {
            CharacterPart::Text { field, text } => HttpPart {
                name: field.to_owned(),
                file_name: None,
                content_type: None,
                data: text.as_bytes().to_vec(),
            },
            CharacterPart::File(part) => media_part(part, given)?,
        });
    }
    Ok((
        Method::POST,
        form.url,
        query,
        RequestBody::Multipart {
            boundary: context.boundary,
            parts,
        },
    ))
}
fn get_character(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let character_id = require_text(&mut *context.fields, "character_id")?;
    let url = get_character_request(&character_id, context.base).map_err(internal)?;
    Ok((Method::GET, url, query, RequestBody::Empty))
}
fn edit(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let extra = context.extra_body.take();
    let upload = context.upload.take().filter(|file| file.field == "video");
    let fields = &mut *context.fields;
    let video_id = require_text(fields, "video_id")?;
    let prompt = require_text(fields, "prompt")?;
    let video_text = opt_text(fields, "video")?;
    let video_file = match (&upload, video_text.as_deref()) {
        (Some(file), _) => Some(MediaBody::Bytes(&file.bytes)),
        (None, Some(text)) => Some(MediaBody::Text(text)),
        (None, None) => None,
    };
    let form = edit_request(VideoEditRequest {
        prompt,
        video_id,
        api_base: context.base.to_owned(),
        video_file,
        extra_body: extra,
        prefetched_source_data: None,
    });
    let body = match form.files {
        Some(part) => {
            let mut parts = field_parts(&form.body)?;
            parts.push(media_part(part, upload.as_ref())?);
            RequestBody::Multipart {
                boundary: context.boundary,
                parts,
            }
        }
        None => json_body(&form.body)?,
    };
    Ok((Method::POST, form.url, query, body))
}
fn extension(mut context: Build<'_>) -> WireResult<Built> {
    let query = query_pairs(context.extra_query.take())?;
    let extra = context.extra_body.take();
    let fields = &mut *context.fields;
    let video_id = require_text(fields, "video_id")?;
    let prompt = require_text(fields, "prompt")?;
    let seconds = require_text(fields, "seconds")?;
    let form = extension_request(VideoExtensionRequest {
        prompt,
        video_id,
        seconds,
        api_base: context.base.to_owned(),
        extra_body: extra,
    });
    Ok((Method::POST, form.url, query, json_body(&form.body)?))
}
