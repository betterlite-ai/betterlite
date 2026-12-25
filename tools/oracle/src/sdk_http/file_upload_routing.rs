use std::collections::BTreeMap;
use std::future::Future;

use serde::{Deserialize, Serialize};

use super::OracleLimits;
use super::call_kind::CallKind;
use super::error::SdkHttpError;
use super::file_provider_write::{FileArg, Purpose};
use super::result::kinds::SdkResult;

mod answer;
mod catalog;
mod run;
mod scan;

// one proxy's model_list, files_settings and legacy balancing, then the steps against it
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub deployments: Option<Vec<DeploymentArg>>,
    pub team_id: Option<String>,
    pub files_settings: Option<Vec<FileSettingArg>>,
    pub loadbalancing: Option<bool>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Upload(UploadStep),
    Scan(ScanStep),
}

// a model_list entry: litellm_params model, api_key and api_base ($API_BASE for the mock), and the model_info.id Router gives it
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentArg {
    pub model_name: String,
    pub model: String,
    pub api_key: String,
    pub api_base: String,
    pub id: String,
}

// a files_settings record as config.yaml writes it; $API_BASE in api_base stands for the mock
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSettingArg {
    pub custom_llm_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
}

// route_create_file's arguments as create_file hands them over
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadStep {
    pub purpose: Purpose,
    pub file: FileArg,
    pub target_model_names: Vec<String>,
    pub model: Option<String>,
    pub target_storage: Option<String>,
    pub custom_llm_provider: String,
    pub is_router_model: bool,
    pub router_model: Option<String>,
}

// _scan_batch_upload's gate: stream false is a bytes upload, and guarded is a request with pre-call guardrails
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanStep {
    pub purpose: Purpose,
    pub passthrough: ScanFlag,
    pub stream: ScanFlag,
    pub guarded: ScanFlag,
    pub content: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScanFlag(pub bool);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub steps: Vec<StepOutcome>,
}

// the routed file's id, or what the step raised; a scan that lets the upload through has neither
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepOutcome {
    pub file_id: Option<String>,
    pub error: Option<RouteFailure>,
}

// a ProxyException or HTTPException keeps its status; a plain exception has none
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteFailure {
    pub status: Option<u16>,
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: Option<String>,
    pub param: Option<String>,
}

impl CallKind for Call {
    // the oracle's guardrails let every record through, so a scan that reads the records is the native tests' job
    fn validate(&self, _limits: &OracleLimits) -> Result<(), SdkHttpError> {
        let reads = self.steps.iter().any(|step| match step {
            Step::Scan(scan) => {
                matches!(scan.purpose, Purpose::Batch)
                    && scan.stream.0
                    && scan.guarded.0
                    && !scan.passthrough.0
            }
            Step::Upload(_) => false,
        });
        if reads {
            return Err(SdkHttpError::Invalid(
                "a scan step that reads the records needs a guardrail the oracle does not have"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn send(
        &self,
        api_base: &str,
        env: &BTreeMap<String, String>,
    ) -> impl Future<Output = Result<SdkResult, SdkHttpError>> {
        run::send(self, api_base, env)
    }
}
