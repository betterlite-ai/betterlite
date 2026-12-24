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
use betterlite_core::api::file_routing_ids::MAX_FILE_LIST_LIMIT;
use betterlite_http::url_path::quote_segment;
use betterlite_openai::files::records::FileObject;
use std::num::NonZeroUsize;

struct Files<'call, 'input> {
    headers: &'call Params,
    request: S3FilesRequest<'input>,
}

impl Files<'_, '_> {
    async fn send<Client>(
        &mut self,
        client: &Client,
        method: &str,
        signed: S3SignedRequest,
    ) -> Result<(ControlPlaneReply, String), NativeError>
    where
        Client: ControlPlaneTransport,
    {
        let mut url = signed.url;
        for (index, (name, value)) in signed.query.into_iter().enumerate() {
            url.push(if index == 0 { '?' } else { '&' });
            url.push_str(&quote_segment(&name));
            url.push('=');
            url.push_str(&quote_segment(&value));
        }
        let mut headers = Vec::new();
        for (name, value) in validate_environment(self.headers, &mut *self.request.litellm_params) {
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

    async fn list<Source, Client>(
        &mut self,
        purpose: Option<&str>,
        max_pages: NonZeroUsize,
        source: &Source,
        client: &Client,
    ) -> Result<Output, NativeError>
    where
        Source: CredentialSource,
        Client: ControlPlaneTransport,
    {
        let mut signed =
            list_files_request(reborrow(&mut self.request), purpose, |settings, region| {
                source.resolve(settings.clone(), region.to_owned())
            })
            .await?;
        let mut files = Vec::new();
        let mut listed: i64 = 0;
        for _page in 0..max_pages.get() {
            let (reply, url) = self.send(client, "GET", signed).await?;
            let context = S3ResponseContext {
                litellm_params: &*self.request.litellm_params,
                access: self.request.access,
                environment: self.request.environment,
            };
            let page = list_files_response(&raw(&reply, "GET", &url), &context)?;
            if collect(&mut files, page, &mut listed) {
                return Ok(Output::Files(files));
            }
            let Some(next) = list_files_next_request(
                reborrow(&mut self.request),
                reply.status,
                &reply.body,
                |settings, region| source.resolve(settings.clone(), region.to_owned()),
            )
            .await?
            else {
                return Ok(Output::Files(files));
            };
            signed = next;
        }
        Err(NativeError::PageLimit)
    }

    async fn object<Source, Client>(
        &mut self,
        method: S3FileMethod,
        id: &str,
        source: &Source,
        client: &Client,
    ) -> Result<Output, NativeError>
    where
        Source: CredentialSource,
        Client: ControlPlaneTransport,
    {
        let name = match method {
            S3FileMethod::Content => "GET",
            S3FileMethod::Delete => "DELETE",
        };
        let signed = object_file_request(
            reborrow(&mut self.request),
            method,
            Some(id),
            |settings, region| source.resolve(settings.clone(), region.to_owned()),
        )
        .await?;
        let (reply, url) = self.send(client, name, signed).await?;
        object_reply(method, id, reply, url)
    }
}

// The signing leaves take the request by value and write headers back for the next send.
const fn reborrow<'borrow>(request: &'borrow mut S3FilesRequest<'_>) -> S3FilesRequest<'borrow> {
    S3FilesRequest {
        optional_params: request.optional_params,
        litellm_params: &mut *request.litellm_params,
        access: request.access,
        environment: request.environment,
        region_inputs: request.region_inputs,
        now: request.now,
    }
}

pub(super) async fn execute<Source, Client>(
    request: &S3FilesRequest<'_>,
    action: FileAction<'_>,
    headers: &Params,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    if request.optional_params.contains_key("s3_endpoint_url") {
        return Err(NativeError::EndpointOverride);
    }
    if let Some(name) = request.optional_params.keys().next() {
        return Err(NativeError::UnsupportedParameter { name: name.clone() });
    }
    let mut params = Params::clone(&*request.litellm_params);
    let mut files = Files {
        headers,
        request: S3FilesRequest {
            optional_params: request.optional_params,
            litellm_params: &mut params,
            access: request.access,
            environment: request.environment,
            region_inputs: request.region_inputs,
            now: request.now,
        },
    };
    match action {
        FileAction::List { purpose, max_pages } => {
            files.list(purpose, max_pages, source, client).await
        }
        FileAction::Content(id) => {
            files
                .object(S3FileMethod::Content, id, source, client)
                .await
        }
        FileAction::Delete(id) => files.object(S3FileMethod::Delete, id, source, client).await,
    }
}

fn collect(files: &mut Vec<FileObject>, page: Vec<FileObject>, listed: &mut i64) -> bool {
    let remaining = MAX_FILE_LIST_LIMIT.saturating_sub(*listed).max(0);
    *listed = listed.saturating_add(i64::try_from(page.len()).unwrap_or(i64::MAX));
    files.extend(
        page.into_iter()
            .take(usize::try_from(remaining).unwrap_or(0)),
    );
    *listed >= MAX_FILE_LIST_LIMIT
}

fn object_reply(
    method: S3FileMethod,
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
                    method: "GET".to_owned(),
                    url,
                },
            })?;
            Ok(Output::Content(Box::new(binary)))
        }
        S3FileMethod::Delete => {
            let args = Params::from([("file_id".to_owned(), RequestValue::Text(id.to_owned()))]);
            let deleted = delete_file_response(&raw(&reply, "DELETE", &url), Some(&args))?;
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
