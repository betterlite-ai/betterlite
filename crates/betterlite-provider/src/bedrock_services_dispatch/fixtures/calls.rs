use super::super::PrepareError;
use super::super::{
    BedrockServicesPrepared, BedrockServicesRequest, Options,
    composition::{CreateInputs, UploadInputs},
    native::{FileAction, Native},
};
use super::{
    Action, DispatchError, Fixture, Images, Job, Operation, Output, Probe, dispatch, images,
};
use betterlite_bedrock::{
    batch_call::{cancel::CancelBatchCall, status::JobStatusCall},
    batch_create::reply::OriginalBatchRequest,
    batch_records::jsonl::BatchRecordContext,
    batch_status::request::RetrieveRequest,
    credentials::CredentialSource,
    request_policy::{Params, RequestValue, aws_params::raw_params},
    s3_access::{S3AccessParams, TrustedValue, frozen_mapping},
    s3_listing::requests::S3FilesRequest,
    signing::target::RegionInputs,
};
use betterlite_models::{
    decisions::Json,
    params::{CallType, ChatParameters, ParameterError, ParameterPolicy},
    resolution::{ResolutionContext, ResolutionRequest},
};
use betterlite_openai::files::records::CreatePurpose;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const REGION: &str = "us-east-1";
const BUCKET: &str = "store/base";
const TIME: i64 = 1_704_067_200;
const MODEL: &str = "bedrock/amazon.titan-embed-text-v2:0";
const UUID: Uuid = Uuid::from_u128(0x1111_1111_2222_4333_8444_5555_5555_5555);

fn params(access: &str) -> Params {
    let keys = Probe::identity();
    Params::from([
        (
            "aws_access_key_id".to_owned(),
            RequestValue::Secret(SecretString::from(access.to_owned())),
        ),
        (
            "aws_secret_access_key".to_owned(),
            RequestValue::Secret(keys.secret_access_key),
        ),
        (
            "aws_region_name".to_owned(),
            RequestValue::Text(REGION.to_owned()),
        ),
        (
            "s3_bucket_name".to_owned(),
            RequestValue::Text(BUCKET.to_owned()),
        ),
        (
            "s3_output_bucket_name".to_owned(),
            RequestValue::Text("export".to_owned()),
        ),
        (
            "aws_batch_role_arn".to_owned(),
            RequestValue::Text("arn:aws:iam::111:role/batch".to_owned()),
        ),
    ])
}

struct Settings {
    fields: Params,
    config: BTreeMap<String, Box<RawValue>>,
    optional: Params,
    secrets: SecretLookup,
    access: S3AccessParams,
    now: SystemTime,
}

impl Settings {
    const fn job<'call>(&'call self, job: &'call Job) -> Native<'call, Probe> {
        let now = self.now;
        let kwargs = &self.config;
        match job {
            Job::Retrieve(batch_id) => Native::Retrieve(
                RetrieveRequest {
                    batch_id: batch_id.as_str(),
                    litellm_params: &self.fields,
                    optional_params: &self.optional,
                    now,
                },
                TIME,
            ),
            Job::Status(batch_id) => Native::Status(
                JobStatusCall {
                    batch_id: batch_id.as_str(),
                    aws_region_name: None,
                    kwargs,
                    now,
                },
                None,
            ),
            Job::Cancel(batch_id) => Native::Cancel(
                CancelBatchCall {
                    batch_id: batch_id.as_str(),
                    aws_region_name: None,
                    kwargs,
                    now,
                },
                None,
            ),
        }
    }

    fn new(identity: &str) -> Result<Self, DispatchError> {
        let fields = params(identity);
        let config = raw_params(&fields).map_err(|source| {
            DispatchError::Prepare(Box::new(PrepareError::Parameters(ParameterError::Encode {
                source,
            })))
        })?;
        let trusted = frozen_mapping([(
            "s3_bucket_name".to_owned(),
            TrustedValue::Text(BUCKET.to_owned()),
        )]);
        Ok(Self {
            fields,
            config,
            optional: Params::new(),
            secrets: SecretLookup::environment_only(),
            access: S3AccessParams {
                trusted,
                bucket_name: None,
                output_bucket_name: None,
            },
            now: UNIX_EPOCH
                .checked_add(Duration::from_hours(473_352))
                .unwrap_or(UNIX_EPOCH),
        })
    }

    fn prepared(
        resolution: &ResolutionContext<'_>,
    ) -> Result<BedrockServicesPrepared, DispatchError> {
        BedrockServicesRequest::prepare(
            &ResolutionRequest {
                model: MODEL,
                custom_llm_provider: None,
                api_key: None,
                api_base: None,
            },
            resolution,
            &Options {
                supported: &[],
                call_type: CallType::Embeddings,
                params: &ChatParameters::default(),
                policy: &ParameterPolicy::default(),
            },
        )
        .map_err(|error| DispatchError::Prepare(Box::new(error)))
    }

    fn upload<'call>(
        &'call mut self,
        prepared: BedrockServicesPrepared,
        file: &'call FileData,
        resolution: &'call ResolutionContext<'call>,
    ) -> Native<'call, Probe> {
        let context = BatchRecordContext {
            aliases: resolution.environment,
            families: &Probe,
            lookup: &Probe,
            resolution,
        };
        Native::Upload(
            prepared,
            UploadInputs {
                file: Some(file),
                purpose: Some(CreatePurpose::Batch),
                litellm_params: &mut self.fields,
                environment: resolution.environment,
                secrets: &self.secrets,
                region_inputs: RegionInputs::default(),
                id: UUID,
                now: self.now,
                context,
                created: TIME,
            },
        )
    }

    fn create<'call>(
        &'call self,
        prepared: BedrockServicesPrepared,
        id: &'call str,
        environment: &'call BTreeMap<String, String>,
    ) -> Native<'call, Probe> {
        let completion_window = "24h";
        let original = OriginalBatchRequest {
            input_file_id: id.to_owned(),
            endpoint: "/v1/chat/completions".to_owned(),
            completion_window: completion_window.to_owned(),
            metadata: Json::Object(IndexMap::new()),
        };
        let inputs = CreateInputs {
            input_file_id: Some(id),
            completion_window: Some(completion_window),
            deployment_params: &self.config,
            environment,
            secrets: &self.secrets,
            job_prefix: None,
            unique_id: "11111111",
            region_inputs: RegionInputs::default(),
            now: self.now,
            original: Box::new(original),
            clock: &|| TIME,
        };
        Native::Create(prepared, inputs)
    }
}

pub(super) async fn run<Resolver>(
    fixture: &Fixture,
    action: &Action,
    source: &Resolver,
    identity: &str,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError>
where
    Resolver: CredentialSource,
{
    if matches!(action, Action::Images { .. }) {
        return run_images_action(fixture, action, resolution).await;
    }
    run_native(fixture, action, source, identity, resolution).await
}

async fn run_native<Resolver>(
    fixture: &Fixture,
    action: &Action,
    source: &Resolver,
    identity: &str,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError>
where
    Resolver: CredentialSource,
{
    let mut settings = Settings::new(identity)?;
    let headers = fixture.headers();
    let request = file_request(
        &settings.optional,
        &mut settings.fields,
        &settings.access,
        resolution.environment,
        settings.now,
    );
    let listing = listing(fixture);
    let file;
    let call = match action {
        Action::Content(id) => Native::Files(request, FileAction::Content(id), &headers),
        Action::Delete(id) => Native::Files(request, FileAction::Delete(id), &headers),
        Action::List => Native::Files(request, listing, &headers),
        Action::Metadata => Native::Metadata,
        Action::Upload(data) => {
            file = jsonl_file(data);
            settings.upload(Settings::prepared(resolution)?, &file, resolution)
        }
        Action::Create(id) => {
            settings.create(Settings::prepared(resolution)?, id, resolution.environment)
        }
        Action::Job(job) => settings.job(job),
        Action::ListBatches => Native::ListBatches,
        Action::Images { .. } => return run_images_action(fixture, action, resolution).await,
    };
    let operation = Operation::<Probe, Probe>::Native(Box::new(call));
    dispatch(operation, source, fixture, Images::default()).await
}

fn file_request<'call>(
    optional: &'call Params,
    fields: &'call mut Params,
    access: &'call S3AccessParams,
    environment: &'call BTreeMap<String, String>,
    now: SystemTime,
) -> S3FilesRequest<'call> {
    S3FilesRequest {
        optional_params: optional,
        litellm_params: fields,
        access,
        environment,
        region_inputs: RegionInputs::default(),
        now,
    }
}

fn listing(fixture: &Fixture) -> FileAction<'static> {
    FileAction::List {
        purpose: Some("batch"),
        max_pages: NonZeroUsize::new(fixture.reply_count()).unwrap_or(NonZeroUsize::MIN),
    }
}

fn jsonl_file(data: &str) -> FileData {
    FileData::Tuple3 {
        filename: Some("input.jsonl".to_owned()),
        content: FileBody::Bytes(data.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    }
}

async fn run_images_action(
    fixture: &Fixture,
    action: &Action,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError> {
    let Action::Images {
        url,
        data,
        batch,
        api_base,
        api_key,
        leaf_api_base,
        leaf_api_key,
    } = action
    else {
        return Err(DispatchError::Prepare(Box::new(PrepareError::Provider)));
    };
    let call = images::Call {
        url,
        data: data.as_deref(),
        batch: *batch,
        api_base: api_base.as_deref(),
        api_key: api_key.as_deref(),
        leaf_api_base: leaf_api_base.as_deref(),
        leaf_api_key: leaf_api_key.as_deref(),
    };
    images::run(fixture, call, resolution).await
}
