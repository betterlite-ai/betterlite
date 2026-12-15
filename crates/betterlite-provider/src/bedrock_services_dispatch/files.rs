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

fn signed_request(
    method: &str,
    signed: S3SignedRequest,
    params: &mut Params,
) -> Result<ControlPlaneRequest, NativeError> {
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
    Ok(ControlPlaneRequest {
        method: method.to_owned(),
        url,
        headers,
        body: Vec::new(),
    })
}

pub(super) async fn execute<Source: CredentialSource, Client: ControlPlaneTransport>(
    request: S3FilesRequest<'_>,
    action: FileAction<'_>,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError> {
    let (method, name, id) = match action {
        FileAction::List { purpose, max_pages } => {
            return list(request, purpose, max_pages, source, client).await;
        }
        FileAction::Content(id) => (S3FileMethod::Content, "GET", id),
        FileAction::Delete(id) => (S3FileMethod::Delete, "DELETE", id),
    };
    let signed = object_file_request(
        S3FilesRequest {
            litellm_params: request.litellm_params,
            ..request
        },
        method,
        Some(id),
        |settings, region| source.resolve(settings.clone(), region.to_owned()),
    )
    .await?;
    let wire = signed_request(name, signed, request.litellm_params)?;
    let url = wire.url.clone();
    let reply = client.send(wire).await?;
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

const fn raw<'a>(reply: &'a ControlPlaneReply, method: &'a str, url: &'a str) -> S3RawResponse<'a> {
    let request = S3ResponseRequest { method, url };
    S3RawResponse {
        status: reply.status,
        body: reply.body.as_slice(),
        headers: reply.headers.as_slice(),
        request,
    }
}

async fn list<Source: CredentialSource, Client: ControlPlaneTransport>(
    request: S3FilesRequest<'_>,
    purpose: Option<&str>,
    max_pages: NonZeroUsize,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError> {
    let mut signed = list_files_request(
        S3FilesRequest {
            litellm_params: request.litellm_params,
            ..request
        },
        purpose,
        |settings, region| source.resolve(settings.clone(), region.to_owned()),
    )
    .await?;
    let mut files = Vec::new();
    for _page in 0..max_pages.get() {
        let wire = signed_request("GET", signed, request.litellm_params)?;
        let url = wire.url.clone();
        let reply = client.send(wire).await?;
        let context = S3ResponseContext {
            litellm_params: request.litellm_params,
            access: request.access,
            environment: request.environment,
        };
        files.extend(list_files_response(&raw(&reply, "GET", &url), &context)?);
        let next = list_files_next_request(
            S3FilesRequest {
                litellm_params: request.litellm_params,
                ..request
            },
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
