use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_ops::worker_options::callback_settings::CallbackSettings;
use betterlite_server_ops::worker_options::{
    DirectoryMode, LaunchOptions, launch_plan, prometheus_directory,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt::Display;

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Input {
    function: String,
    options: Option<LaunchOptions>,
    workers: Option<u32>,
    settings: Option<CallbackSettings>,
    metrics_port: Option<u16>,
    #[serde(default)]
    environment: BTreeMap<String, String>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input.function.as_str() {
            "launch_plan" => {
                let Some(options) = input.options.as_ref() else {
                    return Err(failure("missing options"));
                };
                match launch_plan(options) {
                    Ok(plan) => serde_json::to_value(plan).map_err(failure),
                    Err(error) => Ok(serde_json::json!({"error": error.to_string()})),
                }
            }
            "callback_configured" => {
                let result = input
                    .settings
                    .as_ref()
                    .is_some_and(CallbackSettings::is_configured);
                Ok(serde_json::Value::Bool(result))
            }
            "prometheus_directory" => {
                let workers = input.workers.unwrap_or(1);
                let directory = prometheus_directory(
                    workers,
                    input.settings.as_ref(),
                    input.metrics_port,
                    &input.environment,
                    DirectoryMode::Plan,
                )
                .map_err(failure)?;
                serde_json::to_value(directory).map_err(failure)
            }
            _ => Err(failure("unknown B4177 function")),
        }
    }
}

fn failure<Error>(error: Error) -> Box<HelperError>
where
    Error: Display,
{
    Box::new(HelperError {
        class: "WorkerLaunchError".to_owned(),
        message: error.to_string(),
        status: None,
        error_type: None,
        param: None,
        code: None,
    })
}
