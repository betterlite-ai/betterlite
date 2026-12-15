use super::{
    BedrockServicesResult as Output,
    native::{FileAction, NativeError},
};
use betterlite_bedrock::{
    batch_call::transport::{ControlPlaneReply, ControlPlaneRequest, ControlPlaneTransport},
    credentials::CredentialSource,
    file_content::{FileContentRequest, RawResponse, transform_file_response},
    request_policy::{Params, RequestValue},
    s3_listing::{
        requests::{
            S3FileMethod, S3FilesRequest, S3SignedRequest, list_files_next_request,
            list_files_request, object_file_request,
        },
        responses::{
            S3RawResponse, S3ResponseContext, S3ResponseRequest, delete_file_response,
            list_files_response,
        },
    },
    s3_signing::validate_environment,
};
use betterlite_http::url_path::quote_segment;
use std::num::NonZeroUsize;

async fn send<Client>(
    client: &Client,
    method: &str,
    signed: S3SignedRequest,
    params: &mut Params,
) -> Result<(ControlPlaneReply, String), NativeError>
where
    Client: ControlPlaneTransport,
{
    let mut url = signed.url;
    let mut delimiter = '?';
    for (name, value) in signed.query {
        url.push(delimiter);
        url.push_str(&quote_segment(&name));
        url.push('=');
        url.push_str(&quote_segment(&value));
        delimiter = '&';
    }
    let mut headers = Vec::new();
    for (name, value) in validate_environment(&Params::new(), params) {
        let RequestValue::Text(text) = value else {
            return Err(NativeError::Header);
        };
        headers.push((name, text));
    }
    let request = ControlPlaneRequest {
        method: method.to_owned(),
        url: url.clone(),
        headers,
        body: Vec::new(),
    };
    let reply = client.send(request).await?;
    Ok((reply, url))
}

// The signing leaves take the request by value and write headers back for the next send.
const fn reborrow<'borrow>(request: &'borrow mut S3FilesRequest<'_>) -> S3FilesRequest<'borrow> {
    S3FilesRequest {
        optional_params: request.optional_params,
        litellm_params: request.litellm_params,
        access: request.access,
        environment: request.environment,
        region_inputs: request.region_inputs,
        now: request.now,
    }
}

pub(super) async fn execute<Source, Client>(
    request: &mut S3FilesRequest<'_>,
    action: FileAction<'_>,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let (method, name, id) = match action {
        FileAction::List { purpose, max_pages } => {
            let first = list_files_request(reborrow(request), purpose, |settings, region| {
                source.resolve(settings.clone(), region.to_owned())
            })
            .await?;
            return list(first, request, max_pages, source, client).await;
        }
        FileAction::Content(id) => (S3FileMethod::Content, "GET", id),
        FileAction::Delete(id) => (S3FileMethod::Delete, "DELETE", id),
    };
    let signed = object_file_request(reborrow(request), method, Some(id), |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let (reply, url) = send(client, name, signed, request.litellm_params).await?;
    object_reply(method, name, id, reply, url)
}

fn object_reply(
    method: S3FileMethod,
    name: &str,
    id: &str,
    reply: ControlPlaneReply,
    url: String,
) -> Result<Output, NativeError> {
    match method {
        S3FileMethod::Content => {
            let binary = transform_file_response(RawResponse {
                status_code: reply.status,
                body: reply.body,
                headers: reply.headers,
                request: FileContentRequest {
                    method: name.to_owned(),
                    url,
                },
            })?;
            Ok(Output::Content(Box::new(binary)))
        }
        S3FileMethod::Delete => {
            let args = Params::from([("file_id".to_owned(), RequestValue::Text(id.to_owned()))]);
            let deleted = delete_file_response(&raw(&reply, name, &url), Some(&args))?;
            Ok(Output::Deleted(deleted))
        }
    }
}

const fn raw<'reply>(
    reply: &'reply ControlPlaneReply,
    method: &'reply str,
    url: &'reply str,
) -> S3RawResponse<'reply> {
    let request = S3ResponseRequest { method, url };
    S3RawResponse {
        status: reply.status,
        body: reply.body.as_slice(),
        headers: reply.headers.as_slice(),
        request,
    }
}

async fn list<Source, Client>(
    mut signed: S3SignedRequest,
    request: &mut S3FilesRequest<'_>,
    max_pages: NonZeroUsize,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let mut files = Vec::new();
    for _page in 0..max_pages.get() {
        let (reply, url) = send(client, "GET", signed, request.litellm_params).await?;
        let context = S3ResponseContext {
            litellm_params: request.litellm_params,
            access: request.access,
            environment: request.environment,
        };
        files.extend(list_files_response(&raw(&reply, "GET", &url), &context)?);
        let next = list_files_next_request(
            reborrow(request),
            reply.status,
            &reply.body,
            |settings, region| source.resolve(settings.clone(), region.to_owned()),
        )
        .await?;
        let Some(page) = next else {
            return Ok(Output::Files(files));
        };
        signed = page;
    }
    Err(NativeError::PageLimit)
}
