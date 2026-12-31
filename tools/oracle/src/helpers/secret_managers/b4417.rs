mod outcome;
mod script;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_secret_managers::secret_contracts::BaseSecretManager as _;
use betterlite_secret_managers::secret_contracts::RotationError;
use betterlite_secret_managers::secret_contracts::options::{
    DeleteOptions, SecretOptions, SecretRotation, SecretTimeout, SecretWrite,
};
use betterlite_secret_managers::vault::HashicorpSecretManager;
use betterlite_secret_managers::vault::target::VaultSecretParams;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use outcome::{infallible, operation_outcome, read_outcome};
use script::{Requests, Route, Script};
use std::mem;
use tokio::runtime::{Builder, Runtime};
use tokio::time::Instant;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    env: BTreeMap<String, String>,
    routes: Vec<Route>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Read {
        name: String,
        #[serde(default)]
        params: Option<VaultSecretParams>,
        #[serde(default)]
        timeout: Option<f64>,
    },
    SyncRead {
        name: String,
        #[serde(default)]
        params: Option<VaultSecretParams>,
        #[serde(default)]
        timeout: Option<f64>,
    },
    Write {
        name: String,
        value: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        params: Option<VaultSecretParams>,
        #[serde(default)]
        timeout: Option<f64>,
    },
    Delete {
        name: String,
        #[serde(default)]
        params: Option<VaultSecretParams>,
        #[serde(default)]
        timeout: Option<f64>,
    },
    Rotate {
        current: String,
        new: String,
        value: String,
        #[serde(default)]
        params: Option<VaultSecretParams>,
        #[serde(default)]
        timeout: Option<f64>,
    },
}

impl Step {
    fn options(&self) -> Result<SecretOptions<'_, VaultSecretParams>, Box<HelperError>> {
        let (params, timeout) = match self {
            Self::Read {
                params, timeout, ..
            }
            | Self::SyncRead {
                params, timeout, ..
            }
            | Self::Write {
                params, timeout, ..
            }
            | Self::Delete {
                params, timeout, ..
            }
            | Self::Rotate {
                params, timeout, ..
            } => (params.as_ref(), *timeout),
        };
        Ok(SecretOptions {
            optional_params: params,
            timeout: timeout_limit(timeout)?,
        })
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .map_err(|source| {
                Box::new(HelperError {
                    message: source.to_string(),
                    class: "RuntimeError".to_owned(),
                    status: None,
                    error_type: None,
                    param: None,
                    code: None,
                })
            })?;
        execute(&runtime, input)
    }
}

fn execute(runtime: &Runtime, input: &Input) -> HelperResult {
    let requests = Requests::default();
    let script = Script::new(&input.routes, Arc::clone(&requests));
    let handle = runtime.handle().clone();
    let clock = Arc::new(move || {
        let _entered = handle.enter();
        Instant::now()
    });
    let manager = match HashicorpSecretManager::new(&input.env, script, clock) {
        Ok(manager) => manager,
        Err(_error) => return Ok(json!({"init": {"ok": false}, "steps": []})),
    };
    let mut steps = Vec::new();
    for step in &input.steps {
        let result = run_step(runtime, &manager, step)?;
        let sent = mem::take(&mut *requests.lock().unwrap_or_else(PoisonError::into_inner));
        steps.push(json!({"result": result, "requests": sent}));
    }
    Ok(json!({"init": {"ok": true}, "steps": steps}))
}

fn run_step(
    runtime: &Runtime,
    manager: &HashicorpSecretManager<Script>,
    step: &Step,
) -> HelperResult {
    let options = step.options()?;
    match step {
        Step::Read { name, .. } => Ok(read_outcome(infallible(
            runtime.block_on(manager.async_read_secret(name, options)),
        ))),
        Step::SyncRead { name, .. } => Ok(read_outcome(infallible(
            manager.sync_read_secret(name, options),
        ))),
        Step::Write {
            name,
            value,
            description,
            ..
        } => {
            let mutation = Mutation::Write {
                name,
                description: description.as_deref(),
            };
            runtime.block_on(mutation_step(manager, value, mutation, options))
        }
        Step::Delete { name, .. } => runtime.block_on(delete_step(manager, name, options)),
        Step::Rotate {
            current,
            new,
            value,
            ..
        } => {
            let mutation = Mutation::Rotate { current, new };
            runtime.block_on(mutation_step(manager, value, mutation, options))
        }
    }
}

enum Mutation<'borrowed> {
    Write {
        name: &'borrowed str,
        description: Option<&'borrowed str>,
    },
    Rotate {
        current: &'borrowed str,
        new: &'borrowed str,
    },
}

async fn mutation_step(
    manager: &HashicorpSecretManager<Script>,
    value: &str,
    mutation: Mutation<'_>,
    options: SecretOptions<'_, VaultSecretParams>,
) -> HelperResult {
    let secret_value = SecretString::from(value);
    let outcome = match mutation {
        Mutation::Write { name, description } => {
            let written = manager
                .async_write_secret(SecretWrite {
                    secret_name: name,
                    secret_value: &secret_value,
                    description,
                    options,
                    tags: None,
                })
                .await;
            operation_outcome(&infallible(written))
        }
        Mutation::Rotate { current, new } => {
            let rotated = manager
                .async_rotate_secret(SecretRotation {
                    current_secret_name: current,
                    new_secret_name: new,
                    new_secret_value: &secret_value,
                    options,
                })
                .await;
            match rotated {
                Ok(result) => operation_outcome(&result),
                Err(RotationError::Operation { source }) => match source {},
                Err(
                    RotationError::CurrentSecretNotFound
                    | RotationError::NewSecretNotVerified
                    | RotationError::SameName,
                ) => json!({"status": "error"}),
            }
        }
    };
    Ok(outcome)
}

async fn delete_step(
    manager: &HashicorpSecretManager<Script>,
    name: &str,
    options: SecretOptions<'_, VaultSecretParams>,
) -> HelperResult {
    let deleted = manager
        .async_delete_secret(
            name,
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: options,
            },
        )
        .await;
    Ok(operation_outcome(&infallible(deleted)))
}

fn timeout_limit(seconds: Option<f64>) -> Result<Option<SecretTimeout>, Box<HelperError>> {
    let Some(limit) = seconds else {
        return Ok(None);
    };
    let duration = Duration::try_from_secs_f64(limit).map_err(|source| {
        Box::new(HelperError {
            message: source.to_string(),
            class: "InvalidInput".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
        })
    })?;
    Ok(Some(SecretTimeout::Total(duration)))
}
