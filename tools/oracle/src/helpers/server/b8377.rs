use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_ops::coord_redis_boot::build::{env_has_redis_target, usage_family};
use betterlite_server_ops::coord_redis_boot::env_refs::{ReferenceRead, resolve_params};
use betterlite_server_ops::coord_redis_boot::error::CoordRedisError;
use betterlite_server_ops::coord_redis_boot::init::config_coordination_params;
use betterlite_server_ops::coord_redis_boot::settings::{
    CoordinationRedisBlock, CoordinationRedisSettings,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    EnvRefs {
        params: Value,
        environment: BTreeMap<String, String>,
    },
    UsageFamily {
        params: Value,
        environment: BTreeMap<String, String>,
    },
    EnvHasTarget {
        environment: BTreeMap<String, String>,
    },
    ConfigError {
        config: Value,
        environment: BTreeMap<String, String>,
    },
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build().or_value_error()?;
        runtime.block_on(execute(input))
    }
}

async fn execute(input: &Input) -> HelperResult {
    match input {
        Input::EnvRefs {
            params,
            environment,
        } => resolved_env_refs(params, environment).await,
        Input::UsageFamily {
            params,
            environment,
        } => family_of(params, environment),
        Input::EnvHasTarget { environment } => Ok(Value::Bool(env_has_redis_target(environment))),
        Input::ConfigError {
            config,
            environment,
        } => config_error_kind(config, environment).await,
    }
}

// litellm hands the builder the validated model with its None fields dropped.
async fn resolved_env_refs(params: &Value, environment: &BTreeMap<String, String>) -> HelperResult {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment.clone())),
    };
    let block = CoordinationRedisBlock {
        value: params.clone(),
    };
    let model = resolve_params(&block, &secrets, ReferenceRead::Secret)
        .await
        .or_value_error()?;
    let mut serialized = serde_json::to_value(&model).or_value_error()?;
    if let Value::Object(fields) = &mut serialized {
        fields.retain(|_name, value| !value.is_null());
    }
    Ok(serialized)
}

fn family_of(params: &Value, environment: &BTreeMap<String, String>) -> HelperResult {
    let model = CoordinationRedisParams::from_value(params).or_value_error()?;
    let family = usage_family(&model, environment).or_value_error()?;
    let name = match family {
        RedisCacheFamily::Cluster => "cluster",
        RedisCacheFamily::Standalone => "standalone",
    };
    Ok(Value::String(name.to_owned()))
}

async fn config_error_kind(config: &Value, environment: &BTreeMap<String, String>) -> HelperResult {
    let read = CoordinationRedisSettings::from_config(config).or_value_error()?;
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment.clone())),
    };
    let kind = match config_coordination_params(&read, &secrets).await {
        Ok(_) => "none",
        Err(CoordRedisError::NotMapping) => "not_mapping",
        Err(CoordRedisError::MissingTarget) => "missing_target",
        Err(_) => "other",
    };
    Ok(Value::String(kind.to_owned()))
}

mod tests;
