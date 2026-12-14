use super::{ProbeOutput, error::OperationError, random::InjectedRandom};
use async_trait::async_trait;
use axum::{Json, response::IntoResponse as _};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_server::router_settings::view::settings_store;
use betterlite_server::routing::fallback_management::parse;
use betterlite_server_ops::fallback_management::{Kind, Repository, Service};
use futures_executor::block_on;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    body: String,
    size: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    status: u16,
    live: Option<Vec<String>>,
}
struct Failing;
#[async_trait]
impl Repository for Failing {
    async fn read(&self) -> Result<Option<JsonData>, ConfigError> {
        Ok(None)
    }
    async fn write(&self, _data: JsonData) -> Result<(), ConfigError> {
        Err(ConfigError::Database(DbError::NoDbConnected))
    }
}
pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load("router_settings: {fallbacks: [{a: [old]}]}")
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let models = ["a", "old", "new"].map(String::from).into_iter().collect();
    let store: Arc<dyn Repository> = Arc::new(Failing);
    let service = Service::new(&config, settings_store(&config), Some(store), Some(models));
    let mut body = input.body.as_bytes().to_vec();
    body.resize(input.size.min(0x0010_0001).max(body.len()), b' ');
    let response = match parse(&body) {
        Ok(data) => {
            block_on(service.change(&data.model, data.fallback_type, Some(data.fallback_models)))
                .map(Json)
                .into_response()
        }
        Err(error) => error.into_response(),
    };
    let status = response.status().as_u16();
    let result = block_on(service.get("a", Kind::General)).map_err(|error| {
        OperationError::InvalidRequest {
            message: error.to_string(),
        }
    })?;
    let live = result.fallback_models;
    Ok(ProbeOutput::FallbackManagement(Output { status, live }))
}
