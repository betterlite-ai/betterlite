mod mapping;

use std::sync::Arc;

use betterlite_core::api::batch_records::{
    BatchFileContent, BatchRecords, BatchRecordsInput, BatchRecordsResult, ReplacedContent,
};
use betterlite_core::api::responses_mcp_events::function_call::is_empty_value;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::records::FilesPurpose;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;

use self::mapping::{file_id_mapping, with_mapping};
use super::LlmProviderLookup;
use crate::call_files::CallFile;
use crate::call_files::wire::{WIRE_EXPECTED, file_json, wire_file};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_batch_create::{
    CreateAttempt, argument, declared_provider, deployment_model, router_error,
};
use crate::router_batch_retrieve::{
    HealthyAnswer, HealthyDeploymentList, probe_messages, specific_flag,
};
use crate::router_call_contract::GenericOutcome;
use crate::router_call_contract::error::GenericError;
use crate::router_completion::CountKind;
use crate::router_completion::types::Deployment;

const FILE: &str = "file";
const PURPOSE: &str = "purpose";
const PASSTHROUGH: &str = "passthrough";
const EXTRA_BODY: &str = "extra_body";
const TARGET_MODEL_NAMES: &str = "target_model_names";
const GCS_BUCKET: &str = "gcs_bucket_name";
const LITELLM_METADATA: &str = "litellm_metadata";
const LITELLM_PROXY: &str = "litellm_proxy";
const MISSING_FILE: &str = "file and file_purpose are required for create_file";
const NO_DEPLOYMENTS: &str = "No healthy deployments found.";

// _acreate_file's ports beside B10143's attempt, which holds each deployment's slot and counts its calls on the acreate_file executor.
pub(crate) struct FileUploads {
    pub(crate) healthy: Arc<dyn HealthyDeploymentList>,
    pub(crate) llm_providers: Arc<dyn LlmProviderLookup>,
    pub(crate) records: BatchRecords,
}

impl FileUploads {
    // _acreate_file: the upload to every healthy deployment of the group at once, each on its own copy of the kwargs.
    pub(crate) async fn upload_all(
        &self,
        attempt: &CreateAttempt,
        group: &str,
        request: &mut RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let specific = specific_flag(request)?;
        let messages = probe_messages(attempt.call.names().probe);
        let healthy = self
            .healthy
            .healthy_deployments(Some(group), &messages, specific, request)
            .await
            .map_err(|error| router_error(error.0))?;
        let deployments = match healthy {
            HealthyAnswer::One(single) => vec![*single],
            HealthyAnswer::Many(pool) => pool,
        };
        let answers = self.upload_each(attempt, &deployments, request).await?;
        let mapping = file_id_mapping(&deployments, &answers)?;
        let Some(first) = answers.into_iter().next() else {
            return Err(GenericError::from(plain_error(NO_DEPLOYMENTS)));
        };
        with_mapping(first, mapping)
    }

    // asyncio.gather: every upload runs to its end, the answers keep deployment order and the first failure to finish is raised.
    async fn upload_each(
        &self,
        attempt: &CreateAttempt,
        deployments: &[Deployment],
        request: &RequestMap,
    ) -> Result<Vec<GenericOutcome>, GenericError> {
        let mut pending = FuturesUnordered::new();
        for (index, deployment) in deployments.iter().enumerate() {
            let upload = self.upload_one(attempt, deployment, request);
            pending.push(async move { (index, upload.await) });
        }
        let mut finished = Vec::new();
        let mut first_error = None;
        while let Some((index, result)) = pending.next().await {
            match result {
                Ok(answer) => finished.push((index, answer)),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        finished.sort_by_key(|entry| entry.0);
        Ok(finished.into_iter().map(|(_, answer)| answer).collect())
    }

    // create_file_for_deployment: this deployment's copy of the kwargs gets its JSONL model and its provider's targets before one held call.
    async fn upload_one(
        &self,
        attempt: &CreateAttempt,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let mut copy = request.clone();
        attempt
            .deployments
            .update(deployment, &mut copy, attempt.call.names().function_name)
            .map_err(router_error)?;
        let data = &deployment.litellm_params;
        let model = deployment_model(data)?;
        // GenericRequest cannot carry the cached transport, so the provider constructs its own.
        drop(
            attempt
                .completion
                .parts
                .clients
                .async_client(deployment, &copy),
        );
        attempt.completion.record_count(model, CountKind::Total);
        let declared = declared_provider(data)?;
        let resolved = self
            .llm_providers
            .get_llm_provider(model, declared)
            .map_err(router_error)?;
        let provider = declared
            .unwrap_or_else(|| resolved.provider.slug())
            .to_owned();
        self.place_file(request, &mut copy, &resolved.model)?;
        add_targets(&mut copy, data, &provider, &resolved.model)?;
        attempt.held_call(deployment, data, &copy, provider).await
    }

    // The file check after total_calls, then B1035's JSONL rewrite to the provider's model name when should_replace_model_in_jsonl says so.
    fn place_file(
        &self,
        request: &RequestMap,
        copy: &mut RequestMap,
        stripped: &str,
    ) -> Result<(), GenericError> {
        let present = |key: &str| request.get(key).filter(|value| !is_empty_value(value));
        let (Some(file), Some(purpose)) = (present(FILE), present(PURPOSE)) else {
            return Err(GenericError::from(plain_error(MISSING_FILE)));
        };
        let passthrough = matches!(request.get(PASSTHROUGH), Some(Json::Bool(true)));
        if !self.should_replace(purpose, passthrough) {
            return Ok(());
        }
        if let Some(rewritten) = self.rewritten(file, stripped)? {
            copy.insert(FILE.to_owned(), rewritten);
        }
        Ok(())
    }

    // A purpose that is no FilesPurpose is not batch, so its file is never rewritten.
    fn should_replace(&self, purpose: &Json, passthrough: bool) -> bool {
        let parsed: Option<FilesPurpose> = serde_json::to_value(purpose)
            .and_then(serde_json::from_value)
            .ok();
        parsed.is_some_and(|typed| {
            let decision = BatchRecordsInput::ShouldReplaceModel {
                purpose: typed,
                passthrough,
            };
            matches!(
                self.records.run(decision),
                Ok(BatchRecordsResult::ShouldReplace(true))
            )
        })
    }

    // replace_model_in_jsonl's InMemoryFile as a file wire, or None when the file goes out as it came.
    fn rewritten(&self, file: &Json, stripped: &str) -> Result<Option<Json>, GenericError> {
        let Some(content) = file_content(file)? else {
            return Ok(None);
        };
        let input = BatchRecordsInput::ReplaceModel {
            file: BatchFileContent::Bytes(content),
            new_model_name: stripped.to_owned(),
        };
        let replaced = self
            .records
            .run(input)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let BatchRecordsResult::Replaced(answer) = replaced else {
            return Ok(None);
        };
        let ReplacedContent::Rewritten(memory) = answer.content else {
            return Ok(None);
        };
        let rewritten = CallFile {
            name: memory.name.to_owned(),
            content_type: Some(memory.content_type.to_owned()),
            bytes: memory.content,
        };
        file_json(rewritten)
            .map(Some)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))
    }
}

// FileTypes as replace_model_in_jsonl reads them: the wire's bytes or a text's content; any other value goes out as it came.
fn file_content(file: &Json) -> Result<Option<Vec<u8>>, GenericError> {
    match file {
        Json::Object(object) => wire_file(object)
            .map(|found| Some(found.bytes))
            .ok_or_else(|| argument(FILE, WIRE_EXPECTED)),
        Json::Text(text) => Ok(Some(text.as_bytes().to_vec())),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => Ok(None),
    }
}

// The target model a litellm_proxy deployment reads from extra_body, and the GCS bucket a deployment names, on this deployment's copy.
fn add_targets(
    copy: &mut RequestMap,
    data: &RequestMap,
    provider: &str,
    stripped: &str,
) -> Result<(), GenericError> {
    if provider == LITELLM_PROXY {
        let mut body = match copy.get(EXTRA_BODY) {
            Some(Json::Object(fields)) => fields.clone(),
            None => JsonObject::new(),
            Some(value) => {
                if !is_empty_value(value) {
                    return Err(argument(EXTRA_BODY, "an object"));
                }
                JsonObject::new()
            }
        };
        body.insert(
            TARGET_MODEL_NAMES.to_owned(),
            Json::Text(stripped.to_owned()),
        );
        copy.insert(EXTRA_BODY.to_owned(), Json::Object(body));
    }
    let Some(bucket) = data.get(GCS_BUCKET) else {
        return Ok(());
    };
    let metadata = copy
        .entry(LITELLM_METADATA.to_owned())
        .or_insert_with(|| Json::Object(JsonObject::new()));
    let Json::Object(fields) = metadata else {
        return Err(argument(LITELLM_METADATA, "an object"));
    };
    fields.insert(GCS_BUCKET.to_owned(), bucket.clone());
    Ok(())
}
