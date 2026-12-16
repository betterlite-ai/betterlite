use super::{
    BedrockServicesPrepared, BedrockServicesResult as Output, Options, native::NativeError,
};
use betterlite_bedrock::{
    aws_endpoints::region::validate_region,
    aws_settings::AUTHENTICATION_PARAMS,
    batch_call::transport::{ControlPlaneReply, ControlPlaneRequest, ControlPlaneTransport},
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
use betterlite_models::params::{ParameterError, ParameterMapping, map_listed_parameters};
use betterlite_openai::files::records::CreatePurpose;
use betterlite_prompts::media_metadata::FileData;
use betterlite_secret_managers::secret_lookup::SecretLookup;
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
        .map(|(name, value)| {
            value.as_str().map_or_else(
                || (name.clone(), RequestValue::Raw(value.to_string())),
                |text| (name.clone(), RequestValue::Text(text.to_owned())),
            )
        })
        .collect()
}

fn reject_sts(params: &Params) -> Result<(), NativeError> {
    if params.contains_key("aws_sts_endpoint") {
        return Err(NativeError::UnsupportedParameter {
            name: "aws_sts_endpoint".to_owned(),
        });
    }
    Ok(())
}

pub(super) fn service_parameters(
    options: &Options<'_>,
    model: &str,
) -> Result<ParameterMapping, ParameterError> {
    let mut mapping = map_listed_parameters(
        options.supported,
        model,
        options.call_type,
        options.params,
        options.policy,
    )?;
    // The shared mapper flattens extra_body, but only top-level fields can select job and S3 settings.
    mapping
        .provider_fields
        .retain(|name, _| match name.as_str() {
            "aws_batch_role_arn"
            | "aws_region_name"
            | "s3_region_name"
            | "s3_encryption_key_id"
            | "s3_bucket_owner" => options
                .params
                .passthrough
                .get(name)
                .is_some_and(|value| !value.is_null()),
            "aws_sts_endpoint" | "aws_bedrock_runtime_endpoint" => true,
            "s3_access_key_id" | "s3_secret_access_key" => false,
            other => !AUTHENTICATION_PARAMS.contains(&other),
        });
    Ok(mapping)
}

fn upload_settings(parameters: &ParameterMapping) -> Result<Params, NativeError> {
    let settings = mapped(parameters);
    if settings.contains_key("s3_endpoint_url") {
        return Err(NativeError::EndpointOverride);
    }
    for (name, value) in &settings {
        let supported = match (name.as_str(), value) {
            ("aws_region_name" | "s3_region_name", RequestValue::Text(region)) => {
                validate_region(Some(region)).is_ok()
            }
            ("s3_encryption_key_id" | "s3_bucket_owner", RequestValue::Text(_)) => true,
            _ => false,
        };
        if !supported {
            return Err(NativeError::UnsupportedParameter { name: name.clone() });
        }
    }
    Ok(settings)
}

async fn send_control<Client>(
    client: &Client,
    request: ControlPlaneRequest,
) -> Result<ControlPlaneReply, NativeError>
where
    Client: ControlPlaneTransport,
{
    let reply = client.send(request).await?;
    if (200..300).contains(&reply.status) {
        Ok(reply)
    } else {
        Err(NativeError::Rejected(reply))
    }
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
    let optional = upload_settings(&prepared.parameters)?;
    inputs
        .litellm_params
        .insert("model".to_owned(), RequestValue::Text(prepared.model.model));
    let mut request = CreateFileRequest {
        model: "",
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
    let put = transform_create_file_request(&mut request, &inputs.context, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let put_request = ControlPlaneRequest {
        method: put.method,
        url: put.url,
        headers: put.headers,
        body: put.data.into_bytes(),
    };
    let reply = send_control(client, put_request).await?;
    let file =
        transform_create_file_response(&*request.litellm_params, &reply.headers, inputs.created)
            .map_err(BatchRecordsError::Signing)?;
    Ok(Output::Uploaded(Box::new(file)))
}

pub(super) async fn create<Source, Client>(
    resolved: BedrockServicesPrepared,
    call_inputs: CreateInputs<'_>,
    credentials: &Source,
    transport: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let mapped_params = mapped(&resolved.parameters);
    reject_sts(&mapped_params)?;
    let encoded_params =
        raw_params(&mapped_params).map_err(|error| ParameterError::Encode { source: error })?;
    let batch_input = CreateBatchInput {
        model: &resolved.model.model,
        input_file_id: call_inputs.input_file_id,
        completion_window: call_inputs.completion_window,
        deployment_params: call_inputs.deployment_params,
        request_params: &encoded_params,
        environment: call_inputs.environment,
        secrets: call_inputs.secrets,
        job_prefix: call_inputs.job_prefix,
        unique_id: call_inputs.unique_id,
        region_inputs: call_inputs.region_inputs,
        now: call_inputs.now,
    };
    let signed_request = transform_create_batch_request(batch_input, |settings, region| {
        credentials.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let response = send_control(
        transport,
        ControlPlaneRequest {
            method: signed_request.method,
            url: signed_request.url,
            headers: signed_request.headers.into_iter().collect(),
            body: signed_request.data.into_bytes(),
        },
    )
    .await?;
    let created = create_batch_reply(&response.body, *call_inputs.original, call_inputs.clock)?;
    Ok(Output::Created(Box::new(created)))
}
