use std::time::Duration;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::executed_batch_runner::error::ExecutedBatchRunnerError;
use betterlite_core::api::executed_batch_runner::runner::{
    ExecutedBatchRunner, RunnerDependencies,
};
use betterlite_core::api::executed_batch_runner::{
    COMPLETION_WINDOW_SECONDS, ExecutedBatchRunnerInput, ExecutedBatchRunnerResult,
    ExecutedBatchRunnerSettings,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use self::events::Event;
use self::scripted::Scripted;

mod events;
mod scripted;

pub(crate) struct Op;

// One executed-batch call plus the store, files, storage, router and clock the case scripts
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    operation: ExecutedBatchRunnerInput,
    #[serde(default)]
    script: Script,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Script {
    content: String,
    wall: Vec<f64>,
    utc_now: String,
    unified_batch_id: String,
    batch: Option<BatchObject>,
    cas: Vec<bool>,
    answers: Vec<Option<JsonObject>>,
    uploads: Vec<String>,
    completion_window_seconds: u32,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            content: String::new(),
            wall: Vec::new(),
            utc_now: "2026-11-17T12:00:00+00:00".to_owned(),
            unified_batch_id: "litellm_batch_unified".to_owned(),
            batch: None,
            cas: Vec::new(),
            answers: Vec::new(),
            uploads: Vec::new(),
            completion_window_seconds: COMPLETION_WINDOW_SECONDS,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum ResultValue {
    Created {
        batch: BatchObject,
    },
    Cancelled {
        batch: BatchObject,
    },
    Failed {
        batch: BatchObject,
    },
    Raised {
        code: String,
        #[serde(rename = "type")]
        error_type: String,
        message: String,
        param: Option<String>,
    },
}

#[derive(Serialize)]
struct Output {
    result: ResultValue,
    events: Vec<Event>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .build()
            .or_value_error()?;
        runtime.block_on(run_call(input))
    }
}

async fn run_call(input: &Input) -> HelperResult {
    let utc_now = DateTime::parse_from_rfc3339(&input.script.utc_now)
        .or_value_error()?
        .with_timezone(&Utc);
    let scripted = Scripted::new(&input.script, utc_now);
    let result = run_operation(&scripted, input).await?;
    serde_json::to_value(Output {
        result,
        events: scripted.events(),
    })
    .or_value_error()
}

async fn run_operation(
    scripted: &Scripted,
    input: &Input,
) -> Result<ResultValue, Box<HelperError>> {
    let runner = build_runner(scripted, settings(&input.script));
    match runner.execute(&input.operation).await {
        Ok(ExecutedBatchRunnerResult::Created(created)) => {
            runner.run(&created.run).await;
            Ok(ResultValue::Created {
                batch: created.batch,
            })
        }
        Ok(ExecutedBatchRunnerResult::Cancelled(batch)) => Ok(ResultValue::Cancelled { batch }),
        Ok(ExecutedBatchRunnerResult::Failed(batch)) => Ok(ResultValue::Failed { batch }),
        Err(ExecutedBatchRunnerError::Proxy(exception)) => Ok(ResultValue::Raised {
            code: exception.code,
            error_type: exception.error_type,
            message: exception.message,
            param: exception.param,
        }),
        Err(error) => Err(Box::new(HelperError {
            class: "RuntimeError".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: error.to_string(),
        })),
    }
}

fn build_runner<'deps>(
    scripted: &'deps Scripted,
    settings: ExecutedBatchRunnerSettings,
) -> ExecutedBatchRunner<'deps, Scripted, Scripted, Scripted, Scripted> {
    ExecutedBatchRunner::new(
        RunnerDependencies {
            store: scripted,
            files: scripted,
            storage: scripted,
            uploader: scripted,
            router: scripted,
            clock: scripted,
            metrics: scripted,
            ids: scripted,
        },
        ApiLimits::default(),
        settings,
    )
}

fn settings(script: &Script) -> ExecutedBatchRunnerSettings {
    ExecutedBatchRunnerSettings {
        concurrency: 1,
        heartbeat: Duration::from_secs(30),
        completion_window_seconds: script.completion_window_seconds,
    }
}
