use std::collections::BTreeMap;

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::entry_point::EntryPoint;
use serde::{Deserialize, Serialize};

use super::call_kind::CallKind;
use super::error::SdkHttpError;
use super::responses_async_create::Call as AsyncCall;
use super::responses_create::{Call as SyncCall, RunOutcome};
use super::result::kinds::SdkResult;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    runs: Vec<PublicRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicRun {
    mode: EntryPoint,
    model: String,
    input: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    runs: Vec<RunOutcome>,
}

impl CallKind for Call {
    async fn send(
        &self,
        api_base: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<SdkResult, SdkHttpError> {
        let mut runs = Vec::new();
        for run in &self.runs {
            let request = projected(run)?;
            runs.extend(collect_runs(run.mode, request, api_base, env).await?);
        }
        Ok(SdkResult::ResponsesPublicDispatch {
            value: Box::new(Outcome { runs }),
        })
    }
}

fn projected(run: &PublicRun) -> Result<Json, SdkHttpError> {
    let signature = match run.mode {
        EntryPoint::Sync => PublicSignature::Sync,
        EntryPoint::Async => PublicSignature::Async,
    };
    let args = [
        JsonValue::Text(run.input.clone()),
        JsonValue::Text(run.model.clone()),
    ];
    let projection = public_request(signature, &args, &BTreeMap::new())
        .map_err(|error| SdkHttpError::Invalid(format!("projection declined: {error:?}")))?;
    transcode(&projection.parameters).map_err(|error| SdkHttpError::Invalid(error.to_string()))
}

async fn collect_runs(
    mode: EntryPoint,
    request: Json,
    api_base: &str,
    env: &BTreeMap<String, String>,
) -> Result<Vec<RunOutcome>, SdkHttpError> {
    match mode {
        EntryPoint::Sync => {
            let outcome = SyncCall {
                runs: vec![request],
            }
            .send(api_base, env)
            .await?;
            let SdkResult::ResponsesCreate { value } = outcome else {
                return Err(SdkHttpError::Invalid(String::from(
                    "unexpected sync result",
                )));
            };
            Ok(value.runs)
        }
        EntryPoint::Async => {
            let outcome = AsyncCall {
                runs: vec![request],
            }
            .send(api_base, env)
            .await?;
            let SdkResult::ResponsesAsyncCreate { value } = outcome else {
                return Err(SdkHttpError::Invalid(String::from(
                    "unexpected async result",
                )));
            };
            Ok(value
                .runs
                .into_iter()
                .map(|result| RunOutcome {
                    result: result.result,
                    failure: result.failure,
                })
                .collect())
        }
    }
}
