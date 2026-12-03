use super::handler::{CreateState, execute};
use crate::api::responses_read_routes::error::internal;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call_step::PreCallOutput;
use async_trait::async_trait;
use axum::{
    Json,
    response::{IntoResponse as _, Response},
};
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_poll_state::{
    access::PollOwner,
    cache::{PollingCache, PollingCacheError},
    generate_polling_id,
    selection::{
        DeploymentProjection, DeploymentProvider, PollingRequest, should_use_polling_for_request,
    },
    store::{NewPollRequest, ResponsePollingStore},
};
use betterlite_core::api::responses_poll_stream::{
    clock::SystemClock,
    ports::{
        ClientInbound, PollChunkSource, PollProcessCall, PollProcessed, PollProcessorError,
        PollRequest, PollRequestProcessor, PollScope,
    },
    worker::BackgroundStreaming,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use futures_util::{StreamExt as _, stream::BoxStream};
use http::request::Parts;
use redis::{Client, RedisResult, aio::MultiplexedConnection};
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

struct RedisPollCache {
    url: SecretString,
    connection: OnceCell<MultiplexedConnection>,
}
impl RedisPollCache {
    async fn connection(&self) -> RedisResult<MultiplexedConnection> {
        self.connection
            .get_or_try_init(|| async {
                Client::open(self.url.expose_secret())?
                    .get_multiplexed_async_connection()
                    .await
            })
            .await
            .cloned()
    }
}
#[async_trait]
impl PollingCache for RedisPollCache {
    async fn read(&self, key: &str) -> Result<Option<Vec<u8>>, PollingCacheError> {
        let result: RedisResult<Option<Vec<u8>>> = async {
            redis::cmd("GET")
                .arg(key)
                .query_async(&mut self.connection().await?)
                .await
        }
        .await;
        result.map_err(|error| PollingCacheError::Read(error.to_string()))
    }
    async fn write(&self, key: &str, value: &str, ttl: i64) -> Result<(), PollingCacheError> {
        let result: RedisResult<()> = async {
            redis::cmd("SET")
                .arg(key)
                .arg(value)
                .arg("EX")
                .arg(ttl)
                .query_async(&mut self.connection().await?)
                .await
        }
        .await;
        result.map_err(|error| PollingCacheError::Write(error.to_string()))
    }
    async fn delete(&self, key: &str) -> Result<i64, PollingCacheError> {
        let result: RedisResult<i64> = async {
            redis::cmd("DEL")
                .arg(key)
                .query_async(&mut self.connection().await?)
                .await
        }
        .await;
        result.map_err(|error| PollingCacheError::Delete(error.to_string()))
    }
}

pub(crate) fn store(config: &Config) -> Arc<ResponsePollingStore> {
    let url = config
        .sections
        .routing_state_store
        .redis_url
        .as_ref()
        .or(config.sections.redis_credentials.url.as_ref());
    let cache = url.map(|value| {
        let backend: Arc<dyn PollingCache> = Arc::new(RedisPollCache {
            url: value.clone(),
            connection: OnceCell::new(),
        });
        backend
    });
    Arc::new(ResponsePollingStore {
        cache,
        ttl: config.sections.responses_poll_state.ttl,
        limits: ApiLimits::default(),
    })
}

pub(super) fn selected(state: &CreateState, data: &Object) -> bool {
    let model = data
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let deployments: Vec<_> = state
        .server
        .executor
        .deployments
        .iter()
        .filter(|deployment| deployment.model_group == model)
        .map(|deployment| DeploymentProvider {
            model: Some(deployment.litellm_model.as_str()),
            custom_llm_provider: None,
        })
        .collect();
    let indices: Vec<_> = (0..deployments.len()).collect();
    should_use_polling_for_request(
        PollingRequest {
            model,
            background: data.get("background").and_then(|value| value.as_bool()) == Some(true),
            redis_available: state.server.responses_polling.cache.is_some(),
        },
        &state.server.config.sections.responses_poll_state,
        Some(&DeploymentProjection {
            indices: &indices,
            deployments: &deployments,
        }),
    )
}

pub(super) async fn admit(
    state: Arc<CreateState>,
    prepared: PreCallOutput,
    context: Option<AuthContext>,
    parts: &Parts,
) -> Response {
    let polling_id = generate_polling_id(Uuid::new_v4());
    let metadata = prepared.data.get("metadata").map(transcode).transpose();
    let Ok(metadata) = metadata else {
        return internal("invalid polling metadata");
    };
    let owner = context.as_ref().map(|auth| {
        PollOwner::from_principal(
            &auth.principal,
            auth.principal.credential_ref.key_id.as_deref().or(auth
                .principal
                .credential_ref
                .token_id
                .as_deref()),
        )
    });
    let response = state
        .server
        .responses_polling
        .create_initial_state(NewPollRequest {
            polling_id: &polling_id,
            created_at: chrono::Utc::now().timestamp(),
            metadata,
            owner,
        })
        .await;
    let Ok(queued) = response else {
        return internal("could not create polling state");
    };
    let Ok(data) = transcode(&prepared.data) else {
        return internal("invalid polling data");
    };
    let scope = PollScope {
        method: parts.method.to_string(),
        path: parts.uri.path().to_owned(),
        headers: parts
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|text| (name.to_string(), text.to_owned()))
            })
            .collect(),
        body: Vec::new(),
    };
    let tasks = parts
        .extensions
        .get::<TaskTracker>()
        .cloned()
        .unwrap_or_default();
    tasks.spawn(async move {
        let processor = BackgroundProcessor {
            state: Arc::clone(&state),
            context,
            logging: Mutex::new(Some(prepared.logging)),
        };
        let result = BackgroundStreaming {
            polling_id: &polling_id,
            data,
            request: PollRequest {
                scope,
                inbound: Box::new(Disconnected),
            },
            store: &state.server.responses_polling,
            processor: &processor,
            clock: &SystemClock::started(),
            redactor: &state.server.executor.redactor,
        }
        .run()
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, "polling worker could not persist its result");
        }
    });
    Json(queued).into_response()
}

struct Disconnected;
#[async_trait]
impl ClientInbound for Disconnected {
    async fn receive(&mut self) {
        std::future::pending::<()>().await;
    }
}
struct BackgroundProcessor {
    state: Arc<CreateState>,
    context: Option<AuthContext>,
    logging: Mutex<Option<LoggingState>>,
}
#[async_trait]
impl PollRequestProcessor for BackgroundProcessor {
    async fn process(
        &self,
        call: PollProcessCall<'_>,
    ) -> Result<PollProcessed, PollProcessorError> {
        let logging = self
            .logging
            .lock()
            .map_err(|error| PollProcessorError {
                message: error.to_string(),
            })?
            .take()
            .ok_or_else(|| PollProcessorError {
                message: String::from("polling call already consumed"),
            })?;
        let data = transcode(call.data).map_err(|error| PollProcessorError {
            message: error.to_string(),
        })?;
        let response = execute(
            &self.state,
            PreCallOutput { data, logging },
            self.context.clone(),
        )
        .await;
        if !response.status().is_success() {
            return Err(PollProcessorError {
                message: format!("polling provider returned {}", response.status()),
            });
        }
        Ok(PollProcessed::Streaming(Box::new(Chunks(
            response.into_body().into_data_stream().boxed(),
        ))))
    }
}
struct Chunks(BoxStream<'static, Result<bytes::Bytes, axum::Error>>);
#[async_trait]
impl PollChunkSource for Chunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, PollProcessorError> {
        self.0
            .next()
            .await
            .transpose()
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(|error| PollProcessorError {
                message: error.to_string(),
            })
    }
}
