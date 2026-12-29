pub(super) mod catalog;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::mock_response::MockResponse;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::text_completion_execution::CompletionExecutor;
use betterlite_redact::secret::Redactor;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use rand::SeedableRng as _;
use tokio::task::JoinSet;

use super::chat_target::ChatTarget;
use crate::routes::chat::streaming::ChatCalls;

// TimedClients stamps this on each attempt before the caller's parameters replace deployment values.
pub(super) const STARTUP_INDEX: &str = "_betterlite_startup_index";

pub(super) struct StartupRow {
    pub(super) index: usize,
    others: Vec<usize>,
}

pub(super) fn startup_ids(config: &Config) -> BTreeMap<String, StartupRow> {
    let mut ids = BTreeMap::<String, StartupRow>::new();
    let generated = generated_ids(config);
    for (index, row) in config.model_list.iter().enumerate() {
        let implicit = generated.get(index).and_then(Option::as_ref);
        let Some(id) = row.model_info.id.as_ref().or(implicit) else {
            continue;
        };
        if let Some(first) = ids.get_mut(id) {
            first.others.push(index);
        } else {
            ids.insert(
                id.clone(),
                StartupRow {
                    index,
                    others: Vec::new(),
                },
            );
        }
    }
    ids
}

fn position(request: &JsonObject) -> Option<usize> {
    let Json::Number(index) = request.get(STARTUP_INDEX)? else {
        return None;
    };
    usize::try_from(index.as_u64()?).ok()
}

pub(super) fn selected_startup<'rows>(
    rows: &'rows [ChatDeployment],
    id: &str,
    request: &JsonObject,
) -> Option<&'rows ChatDeployment> {
    if request.contains_key(STARTUP_INDEX) {
        return rows
            .get(position(request)?)
            .filter(|row| row.model_id == id);
    }
    // The cache picker and direct SDK calls have no router selection.
    rows.iter().find(|row| row.model_id == id)
}

fn flag(request: &JsonObject, key: &str) -> Option<bool> {
    if let Some(Json::Bool(value)) = request.get(key) {
        Some(*value)
    } else {
        None
    }
}

impl ChatTarget {
    pub(super) async fn attempt_calls(
        &self,
        id: &str,
        request: &JsonObject,
    ) -> Result<Arc<ChatCalls>, CallError> {
        let shared = &self.client.calls;
        if !request.contains_key(STARTUP_INDEX) {
            return Ok(Arc::clone(shared));
        }
        let index = position(request);
        let root = &shared.executor.client;
        let configured = root.deployments.get(id);
        let verification = index
            .and_then(|row| self.rows.verification.get(row))
            .copied()
            .flatten();
        let requested = flag(request, "ssl_verify").or(verification);
        let timeout = flag(request, "mock_timeout");
        let variant = index.and_then(|row| configured?.deployments.get(&row.to_string()));
        if index.is_some()
            && variant.is_none()
            && requested == verification
            && timeout.is_none()
            && !root.network_mock
        {
            return Ok(Arc::clone(shared));
        }
        let client = if let Some(flag) = requested.filter(|flag| Some(*flag) != verification) {
            self.override_client(root, flag).await?
        } else if let Some(client) = index.and(variant.or(configured)) {
            client.clone()
        } else {
            let mut default_client = root.clone();
            default_client.deployments = Arc::default();
            default_client
        };
        Ok(Arc::new(isolated(
            shared,
            client,
            self.selected_mock(id, index, timeout),
        )))
    }

    fn selected_mock(&self, id: &str, index: Option<usize>, timeout: Option<bool>) -> MockSettings {
        let settings = &self.rows.mocks;
        let shared = &self.client.calls.executor.mock;
        let mut mock = MockSettings {
            responses: BTreeMap::new(),
            mock_timeouts: BTreeSet::new(),
            usage: shared.usage,
            permission: shared.permission,
        };
        let response = index
            .and_then(|row| settings.deployments.get(row))
            .and_then(Option::as_ref);
        let loaded = index
            .and_then(|row| settings.mock_timeouts.get(row))
            .copied();
        if timeout.or(loaded) == Some(true) {
            mock.mock_timeouts.insert(id.to_owned());
            mock.responses
                .insert(id.to_owned(), MockResponse::Text(String::new()));
        }
        if let Some(answer) = response {
            mock.responses.insert(id.to_owned(), answer.clone());
        }
        mock
    }

    async fn override_client(
        &self,
        root: &ProxiedClient,
        flag: bool,
    ) -> Result<ProxiedClient, CallError> {
        if root.network_mock {
            return Ok(root.clone());
        }
        let Some(Ok(tls)) = self.rows.overrides.get(&flag) else {
            return Err(CallError::from(plain_error("invalid TLS settings")));
        };
        let policy = Arc::clone(&root.policy);
        let pool = Arc::clone(&self.rows.pool);
        let selected = tls.clone();
        let mut blocking = JoinSet::new();
        // Building a policy the file did not select can require reading a certificate.
        blocking.spawn_blocking(move || pool.client(&selected, &policy));
        match blocking.join_next().await {
            Some(Ok(Ok(client))) => Ok(client),
            Some(Ok(Err(_)) | Err(_)) | None => Err(CallError::from(plain_error(
                "could not initialize the TLS client",
            ))),
        }
    }
}

fn isolated(shared: &ChatCalls, client: ProxiedClient, mock: MockSettings) -> ChatCalls {
    let source = &shared.executor;
    let random = source
        .random
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fork();
    let completion = CompletionExecutor::new(client.clone(), Arc::clone(&source.model_cost));
    let executor = ChatExecutor {
        client,
        mock,
        deployments: Vec::new(),
        random: Mutex::new(random),
        model_cost: Arc::clone(&source.model_cost),
        catalog: source.catalog.clone(),
        redactor: Redactor::clone(&source.redactor),
        clock: source.clock,
        next_id: source.next_id,
        mock_chat: source.mock_chat,
        mock_embedding: source.mock_embedding,
        vertex_chat: source.vertex_chat.as_ref().map(Arc::clone),
        vertex_dispatch_settings: source.vertex_dispatch_settings.clone(),
    };
    ChatCalls {
        executor: Arc::new(executor),
        completion,
        counter: Arc::clone(&shared.counter),
        anthropic: Arc::clone(&shared.anthropic),
        regional: Arc::clone(&shared.regional),
        self_hosted: Arc::clone(&shared.self_hosted),
        subscription: Arc::clone(&shared.subscription),
        azure: Arc::clone(&shared.azure),
        legacy: Arc::clone(&shared.legacy),
        system_messages_first: shared.system_messages_first,
    }
}
