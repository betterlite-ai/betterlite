use std::collections::BTreeMap;

use betterlite_bedrock::credentials::CredentialSource as _;
use betterlite_bedrock::request_policy::{Params, RequestValue};
use betterlite_bedrock::s3_access::{
    S3AccessParams, TrustedModelCredentials, TrustedValue, frozen_mapping,
};
use betterlite_bedrock::s3_listing::requests::{S3FileMethod, S3FilesRequest, object_file_request};
use betterlite_bedrock::s3_listing::responses::{
    S3RawResponse, S3ResponseRequest, delete_file_response,
};
use betterlite_bedrock::s3_signing::validate_environment;
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};
use betterlite_http::proxy::outbound::text_headers;
use betterlite_openai::files::records::FileDeleted;
use betterlite_vertex::google_count_tokens::transport::header_map;
use betterlite_vertex::vertex_files::auth::{self, EnvironmentRequest};
use betterlite_vertex::vertex_files::error::VertexFilesError;
use betterlite_vertex::vertex_files::records::deleted_file;
use betterlite_vertex::vertex_files::targets::{ReadTarget, read_url};
use betterlite_vertex::vertex_gcs_access::bucket::{
    BucketCandidates, GCS_BATCH_BUCKET_ENV, GCS_BUCKET_ENV,
};
use futures_util::FutureExt as _;
use http::HeaderMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::resources::{Resource, checked_body};
use super::{Failure, ServerState, refused};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;

fn access(resource: &Resource<'_>) -> TrustedModelCredentials {
    let names = [
        "s3_bucket_name",
        "s3_output_bucket_name",
        "allow_legacy_cloud_file_ids",
    ];
    frozen_mapping(names.into_iter().filter_map(|name| {
        let value = resource.credential(name)?;
        Some((name.to_owned(), TrustedValue::Text(value)))
    }))
}

pub(super) async fn vertex(resource: &Resource<'_>) -> Result<FileDeleted, Failure> {
    let (url, options) = vertex_request(resource)
        .map_err(|error| refused(error.status_code().unwrap_or(500), &error))?;
    let fields = vertex_headers(resource.server, resource.params.api_key, &options).await?;
    resource.send(&url, fields).await.and_then(checked_body)?;
    Ok(deleted_file(Some(&url)))
}

pub(super) fn vertex_request(
    resource: &Resource<'_>,
) -> Result<(String, ResourceSdkRequestOptions), VertexFilesError> {
    let env = &resource.server.shared.environment;
    let url = read_url(
        resource.id,
        &BucketCandidates {
            deployment: resource.credential("gcs_bucket_name"),
            deployment_alias: resource.credential("bucket_name"),
            batch_environment: env.get(GCS_BATCH_BUCKET_ENV).cloned(),
            environment: env.get(GCS_BUCKET_ENV).cloned(),
        },
        &access(resource),
        ReadTarget::Metadata,
    )?;
    let values = resource.params.credentials.map(|auth| &auth.values);
    let options = ResourceSdkRequestOptions {
        api_base: None,
        api_version: None,
        api_key: None,
        organization: None,
        vertex_project: resource.credential("vertex_project"),
        vertex_location: resource.credential("vertex_location"),
        vertex_credentials: values
            .and_then(|map| map.get("vertex_credentials"))
            .cloned(),
    };
    Ok((url, options))
}

pub(super) async fn vertex_headers(
    server: &ServerState,
    api_key: Option<&SecretString>,
    options: &ResourceSdkRequestOptions,
) -> Result<HeaderMap, Failure> {
    let settings = ResourceSdkSettings::from(&server.config.sections.resource_sdk_settings);
    let secrets = &server.shared.live_secrets;
    let target = settings
        .vertex_target(options, secrets)
        .await
        .map_err(|error| refused(500, &error))?;
    let credentials = ResourceSdkSettings::vertex_credential_text(options, secrets)
        .await
        .map_err(|error| refused(500, &error))?
        .map(|value| ConfiguredCredentials::from_text(value.expose_secret().to_owned()))
        .transpose()
        .map_err(|error| refused(500, &error))?;
    let request = EnvironmentRequest {
        headers: BTreeMap::new(),
        api_key,
        credentials: credentials.as_ref(),
        project: target.project.as_deref(),
    };
    let headers = auth::validate_environment(request, &vertex_credential_cache(server))
        .await
        .map_err(|error| refused(500, &error))?;
    header_map(&headers).map_err(|error| refused(500, &error))
}

fn s3_parameters(resource: &Resource<'_>) -> Params {
    let Some(trusted) = resource.params.credentials else {
        return Params::new();
    };
    trusted
        .values
        .iter()
        .filter(|(name, _)| name.starts_with("s3_") || name.starts_with("aws_"))
        .map(|(name, value)| {
            let parameter = if name == "aws_session_tags" {
                RequestValue::Raw(value.expose_secret().to_owned())
            } else {
                RequestValue::Secret(value.clone())
            };
            (name.clone(), parameter)
        })
        .collect()
}

pub(super) async fn bedrock(resource: &Resource<'_>) -> Result<FileDeleted, Failure> {
    let shared = &resource.server.shared;
    let environment = &shared.environment;
    let mut params = s3_parameters(resource);
    let request = S3FilesRequest {
        optional_params: &Params::new(),
        litellm_params: &mut params,
        access: &S3AccessParams {
            trusted: access(resource),
            bucket_name: None,
            output_bucket_name: None,
        },
        environment,
        region_inputs: RegionInputs {
            environment_region_name: environment.get("AWS_REGION_NAME").map(String::as_str),
            environment_region: environment.get("AWS_REGION").map(String::as_str),
            session_region: None,
        },
        now: (resource.now)(),
    };
    let chain = &shared.aws_credentials;
    let signed = object_file_request(
        request,
        S3FileMethod::Delete,
        Some(resource.id),
        |settings, region| chain.resolve(settings.clone(), region.to_owned()).boxed(),
    )
    .await
    .map_err(|error| refused(error.status_code().unwrap_or(500), &error))?;
    send_signed(resource, &signed.url, &mut params).await
}

async fn send_signed(
    resource: &Resource<'_>,
    url: &str,
    params: &mut Params,
) -> Result<FileDeleted, Failure> {
    let mut headers = BTreeMap::new();
    for (name, value) in validate_environment(&Params::new(), params) {
        let RequestValue::Text(text) = value else {
            return Err(refused(500, &"invalid S3 header"));
        };
        headers.insert(name, SecretString::from(text));
    }
    let fields = header_map(&headers).map_err(|error| refused(500, &error))?;
    let reply = resource.send(url, fields).await?;

    let raw = S3RawResponse {
        status: reply.status,
        body: &reply.body,
        headers: &text_headers::<Vec<_>>(&reply.headers),
        request: S3ResponseRequest {
            method: "DELETE",
            url,
        },
    };
    let id = RequestValue::Text(resource.id.to_owned());
    let args = Params::from([("file_id".to_owned(), id)]);
    delete_file_response(&raw, Some(&args))
        .map_err(|error| refused(error.status_code().unwrap_or(500), &error))
}
