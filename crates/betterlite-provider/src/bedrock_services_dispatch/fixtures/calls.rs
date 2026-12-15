use super::super::{
    BedrockServicesRequest, Options,
    native::{FileAction, Native},
};
use super::{Action, DispatchError, Fixture, Images, Job, Operation, Output, Probe, dispatch};
use betterlite_bedrock::{
    batch_call::{cancel::CancelBatchCall, status::JobStatusCall},
    batch_create::{reply::OriginalBatchRequest, request::build::CreateBatchInput},
    batch_records::{jsonl::BatchRecordContext, upload::CreateFileRequest},
    batch_status::request::RetrieveRequest,
    credentials::CredentialSource,
    request_policy::{Params, RequestValue, aws_params::raw_params},
    s3_access::{S3AccessParams, TrustedValue, frozen_mapping},
    s3_listing::requests::S3FilesRequest,
    signing::target::RegionInputs,
};
use betterlite_models::{
    catalog::ModelCatalog,
    decisions::Json,
    json_provider_registry::JSONProviderRegistry,
    params::{CallType, ChatParameters, ParameterPolicy},
    provider_defaults_a::policies::ProviderPolicies,
    provider_defaults_b::globals::GlobalCredentials,
    resolution::{ResolutionContext, ResolutionRequest},
};
use betterlite_openai::files::records::CreatePurpose;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet},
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
    model: String,
    fields: Params,
    config: BTreeMap<String, Box<RawValue>>,
    optional: Params,
    empty: BTreeMap<String, Box<RawValue>>,
    secrets: SecretLookup,
    access: S3AccessParams,
    now: SystemTime,
}

impl Settings {
    const fn job<'a>(&'a self, job: &'a Job) -> Native<'a, Probe> {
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

    fn new(identity: &str, context: &ResolutionContext<'_>) -> Result<Self, DispatchError> {
        let fields = params(identity);
        let config = raw_params(&fields)?;
        let prepared = BedrockServicesRequest::prepare(
            &ResolutionRequest {
                model: MODEL,
                custom_llm_provider: None,
                api_key: None,
                api_base: None,
            },
            context,
            Options {
                supported: &[],
                call_type: CallType::Embeddings,
                params: &ChatParameters::default(),
                policy: &ParameterPolicy::default(),
            },
        )
        .map_err(Box::new)?;

        let trusted = frozen_mapping([(
            "s3_bucket_name".to_owned(),
            TrustedValue::Text(BUCKET.to_owned()),
        )]);
        Ok(Self {
            model: prepared.0.model.model,
            fields,
            config,
            optional: Params::new(),
            empty: BTreeMap::new(),
            secrets: SecretLookup::environment_only(),
            access: S3AccessParams {
                trusted,
                bucket_name: None,
                output_bucket_name: None,
            },
            now: UNIX_EPOCH
                .checked_add(Duration::from_secs(1_704_067_200))
                .unwrap_or(UNIX_EPOCH),
        })
    }

    fn upload<'a>(
        &'a mut self,
        file: &'a FileData,
        resolution: &'a ResolutionContext<'a>,
    ) -> Native<'a, Probe> {
        let request = CreateFileRequest {
            model: &self.model,
            file: Some(file),
            purpose: Some(CreatePurpose::Batch),
            optional_params: &self.optional,
            litellm_params: &mut self.fields,
            environment: resolution.environment,
            secrets: &self.secrets,
            region_inputs: RegionInputs::default(),
            id: UUID,
            now: self.now,
        };
        let records = BatchRecordContext {
            aliases: resolution.environment,
            families: &Probe,
            lookup: &Probe,
            resolution,
        };
        Native::Upload(request, records, TIME)
    }

    fn create<'a>(
        &'a self,
        id: &'a str,
        environment: &'a BTreeMap<String, String>,
    ) -> Native<'a, Probe> {
        let original = OriginalBatchRequest {
            input_file_id: id.to_owned(),
            endpoint: "/v1/chat/completions".to_owned(),
            completion_window: "24h".to_owned(),
            metadata: Json::Object(IndexMap::new()),
        };
        let request = CreateBatchInput {
            model: &self.model,
            input_file_id: Some(id),
            completion_window: Some("24h"),
            deployment_params: &self.config,
            request_params: &self.empty,
            environment,
            secrets: &self.secrets,
            job_prefix: None,
            unique_id: "11111111",
            region_inputs: RegionInputs::default(),
            now: self.now,
        };
        Native::Create(request, Box::new(original), &|| TIME)
    }
}

impl Fixture {
    pub async fn execute_as<Resolver: CredentialSource>(
        &self,
        action: &Action,
        identity: &str,
        source: &Resolver,
    ) -> Result<Output, DispatchError> {
        let environment = BTreeMap::new();
        let resolution = ResolutionContext {
            catalog: &ModelCatalog::default(),
            known_model_names: &BTreeSet::new(),
            custom_providers: &BTreeSet::new(),
            environment: &environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };

        let settings = Settings::new(identity, &resolution)?;
        self.run(action, source, settings, &resolution).await
    }

    async fn run<Resolver: CredentialSource>(
        &self,
        action: &Action,
        source: &Resolver,
        mut settings: Settings,
        resolution: &ResolutionContext<'_>,
    ) -> Result<Output, DispatchError> {
        let environment = resolution.environment;
        let request = S3FilesRequest {
            optional_params: &settings.optional,
            litellm_params: &mut settings.fields,
            access: &settings.access,
            environment,
            region_inputs: RegionInputs::default(),
            now: settings.now,
        };
        let file;
        let call = match action {
            Action::Content(id) => Native::Files(request, FileAction::Content(id)),
            Action::Delete(id) => Native::Files(request, FileAction::Delete(id)),
            Action::List => {
                let max_pages = NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN);
                let list = FileAction::List {
                    purpose: Some("batch"),
                    max_pages,
                };
                Native::Files(request, list)
            }
            Action::Metadata => Native::Metadata,
            Action::Upload(data) => {
                file = FileData::Tuple3 {
                    filename: Some("input.jsonl".to_owned()),
                    content: FileBody::Bytes(data.as_bytes().to_vec()),
                    content_type: Some("application/jsonl".to_owned()),
                };

                settings.upload(&file, resolution)
            }
            Action::Create(id) => settings.create(id, environment),
            Action::Job(job) => settings.job(job),
            Action::ListBatches => Native::ListBatches,
            Action::Images { url, data, batch } => {
                return self.images(url, data.as_deref(), *batch).await;
            }
        };
        let operation = Operation::<Probe, Probe>::Native(Box::new(call));
        dispatch(operation, source, self, Images::default()).await
    }
}
