use super::{BedrockServicesPrepared, BedrockServicesResult as Output, native::NativeError};
use betterlite_bedrock::{
    batch_call::transport::{ControlPlaneRequest, ControlPlaneTransport},
    batch_create::{
        reply::{OriginalBatchRequest, create_batch_reply},
        request::{build::CreateBatchInput, sign::transform_create_batch_request},
    },
    batch_records::{
        error::BatchRecordsError,
        jsonl::BatchRecordContext,
        upload::{CreateFileRequest, transform_create_file_request},
    },
    bedrock_model_capabilities::ModelInfoLookup,
    credentials::CredentialSource,
    request_policy::{Params, RequestValue, aws_params::raw_params},
    s3_signing::file_object::transform_create_file_response,
    signing::target::RegionInputs,
};
use betterlite_models::params::{ParameterError, ParameterMapping};
use betterlite_openai::files::records::CreatePurpose;
use betterlite_prompts::media_metadata::FileData;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;
use serde_json::value::RawValue;
use std::{collections::BTreeMap, time::SystemTime};
use uuid::Uuid;

pub struct UploadInputs<'call, Lookup> {
    pub file: Option<&'call FileData>,
    pub purpose: Option<CreatePurpose>,
    pub litellm_params: &'call mut Params,
    pub environment: &'call BTreeMap<String, String>,
    pub secrets: &'call SecretLookup,
    pub region_inputs: RegionInputs<'call>,
    pub id: Uuid,
    pub now: SystemTime,
    pub context: BatchRecordContext<'call, Lookup>,
    pub created: i64,
}

pub struct CreateInputs<'call> {
    pub input_file_id: Option<&'call str>,
    pub completion_window: Option<&'call str>,
    pub deployment_params: &'call BTreeMap<String, Box<RawValue>>,
    pub environment: &'call BTreeMap<String, String>,
    pub secrets: &'call SecretLookup,
    pub job_prefix: Option<&'call str>,
    pub unique_id: &'call str,
    pub region_inputs: RegionInputs<'call>,
    pub now: SystemTime,
    pub original: Box<OriginalBatchRequest>,
    pub clock: &'call (dyn Fn() -> i64 + Sync),
}

fn mapped(parameters: &ParameterMapping) -> Params {
    parameters
        .standard
        .iter()
        .chain(&parameters.provider_fields)
        .map(|(name, value)| match value.as_str() {
            Some(text) => (name.clone(), RequestValue::Text(text.to_owned())),
            None => (name.clone(), RequestValue::Raw(value.to_string())),
        })
        .collect()
}

pub(super) async fn upload<Lookup, Source, Client>(
    prepared: BedrockServicesPrepared,
    inputs: UploadInputs<'_, Lookup>,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Lookup: ModelInfoLookup,
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let optional = mapped(&prepared.parameters);
    if optional.contains_key("s3_endpoint_url") {
        return Err(NativeError::EndpointOverride);
    }
    let request = CreateFileRequest {
        model: &prepared.model.model,
        file: inputs.file,
        purpose: inputs.purpose,
        optional_params: &optional,
        litellm_params: inputs.litellm_params,
        environment: inputs.environment,
        secrets: inputs.secrets,
        region_inputs: inputs.region_inputs,
        id: inputs.id,
        now: inputs.now,
    };
    upload_request(request, inputs.context, inputs.created, source, client).await
}

pub(super) async fn create<Source, Client>(
    prepared: BedrockServicesPrepared,
    inputs: CreateInputs<'_>,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let params = mapped(&prepared.parameters);
    let request_params = raw_params(&params).map_err(|source| ParameterError::Encode { source })?;
    let request = CreateBatchInput {
        model: &prepared.model.model,
        input_file_id: inputs.input_file_id,
        completion_window: inputs.completion_window,
        deployment_params: inputs.deployment_params,
        request_params: &request_params,
        environment: inputs.environment,
        secrets: inputs.secrets,
        job_prefix: inputs.job_prefix,
        unique_id: inputs.unique_id,
        region_inputs: inputs.region_inputs,
        now: inputs.now,
    };
    create_request(request, *inputs.original, inputs.clock, source, client).await
}

async fn create_request<Source, Client>(
    input: CreateBatchInput<'_>,
    original: OriginalBatchRequest,
    clock: &(dyn Fn() -> i64 + Sync),
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let signed = transform_create_batch_request(input, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let request = ControlPlaneRequest {
        method: signed.method,
        url: signed.url,
        headers: signed.headers.into_iter().collect(),
        body: signed.data.into_bytes(),
    };
    let reply = client.send(request).await?;
    if !(200..300).contains(&reply.status) {
        return Err(NativeError::Rejected(reply));
    }
    let batch = create_batch_reply(&reply.body, original, clock)?;
    Ok(Output::Created(Box::new(batch)))
}

async fn upload_request<Lookup, Source, Client>(
    mut request: CreateFileRequest<'_>,
    context: BatchRecordContext<'_, Lookup>,
    created: i64,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Lookup: ModelInfoLookup,
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let put = transform_create_file_request(&mut request, &context, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let reply = client
        .send(ControlPlaneRequest {
            method: put.method,
            url: put.url,
            headers: put.headers,
            body: put.data.into_bytes(),
        })
        .await?;
    if !(200..300).contains(&reply.status) {
        return Err(NativeError::Rejected(reply));
    }
    let file = transform_create_file_response(&*request.litellm_params, &reply.headers, created)
        .map_err(BatchRecordsError::Signing)?;
    Ok(Output::Uploaded(Box::new(file)))
}
