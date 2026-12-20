use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use betterlite_config::sections::openai_credentials::Settings as Credentials;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_core::operation::chat::ChatCall;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::completion_call::bridge_facts::ModelBridgeFacts;
use betterlite_sdk::completion_call::ports::{NoFoundryRules, NoMcpLoop};
use betterlite_sdk::completion_call::target::CompletionTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::args::CompletionSettings;
use betterlite_sdk::completion_request::ports::{
    CompletionPorts, ModelMetadata as _, ProviderLookup,
};
use betterlite_server_ops::policy_catalog_routes::sdk::SdkSuggestModel;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use crate::routes::chat::streaming::ChatCalls;
use crate::state::ServerState;

use super::model::{CompletionError, SetupError};
use super::ports::{Deadline, Runtime};

pub(super) struct Client {
    pub(super) calls: Arc<ChatCalls>,
    metadata: SdkSuggestModel,
    tables: CatalogTables,
    credentials: Credentials,
    defaults: OpenAiDefaults,
    runtime: Arc<Runtime>,
}

impl Client {
    pub(super) fn from_server(state: &ServerState) -> Result<Self, SetupError> {
        let executor = direct_executor(&state.executor)?;
        let calls = ChatCalls::new(&state.config, Arc::new(executor), state).map_err(Box::new)?;
        let credentials = state.config.sections.openai_credentials.clone();
        let settings = &state.config.sections.resource_sdk_settings;
        let defaults = OpenAiDefaults {
            api_bases: vec![credentials.api_base.clone()],
            api_keys: settings.openai_api_key.iter().cloned().collect(),
            organization: credentials.organization.clone(),
            request_timeout: state.config.litellm_settings.request_timeout,
            global_drop_params: state.config.sections.drop_params.policy.global_drop_params,
        };
        let metadata = SdkSuggestModel::new(
            state.shared.client.clone(),
            state.shared.environment.clone(),
        );
        Ok(Self {
            calls: Arc::new(calls),
            metadata,
            tables: CatalogTables::new(Arc::clone(&state.shared.bundled_catalog)),
            credentials,
            defaults,
            runtime: Arc::new(Runtime {
                start: Instant::now(),
            }),
        })
    }

    fn deployment(&self, model: &str) -> Result<ChatDeployment, CompletionError> {
        let resolved = self.metadata.resolve_provider(&ProviderLookup {
            model,
            api_base: None,
            api_key: None,
            custom_llm_provider: None,
        })?;
        let params = LiteLlmParams {
            model: Some(model.to_owned()),
            api_key: resolved.api_key,
            api_base: resolved.api_base,
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            ssl_verify: None,
            rpm: None,
            tpm: None,
            weight: None,
        };
        // B5656 dispatches by the SDK's resolved name, which may have lost a provider prefix.
        let entry = ModelDeployment {
            model_name: model.to_owned(),
            model_info: ModelInfo {
                id: Some(resolved.model),
                access_groups: Vec::new(),
            },
            litellm_params: params,
        };
        Ok(ChatDeployment::resolve_with(
            &entry,
            &self.defaults,
            None,
            &self.tables.context(),
        )?)
    }

    pub(super) async fn invoke(
        &self,
        model: &str,
        args: RequestMap,
        calls: Arc<dyn ChatCall>,
    ) -> Result<CallOutcome, CompletionError> {
        let deployment = self.deployment(model)?;
        let bridge = ModelBridgeFacts {
            facts: &self.metadata,
            foundry: &NoFoundryRules,
            openai: self.credentials.clone(),
            litellm_api_base: None,
        };
        let deadline = Deadline(deployment.timeout);
        let inner = self.target(deployment, &bridge, &deadline, calls)?;
        let target = AsyncCompletionTarget {
            inner,
            callbacks: &[],
            fake_stream: self.runtime.as_ref(),
        };
        Ok(target.call(args, None).await.map_err(Box::new)?)
    }

    fn target<'call>(
        &'call self,
        deployment: ChatDeployment,
        bridge: &'call ModelBridgeFacts<'call, NoFoundryRules>,
        deadline: &'call Deadline,
        calls: Arc<dyn ChatCall>,
    ) -> Result<CompletionTarget<'call>, CompletionError> {
        let runtime = self.runtime.as_ref();
        Ok(CompletionTarget {
            settings: CompletionSettings::default(),
            ports: CompletionPorts {
                model_metadata: &self.metadata,
                prompt: runtime,
                bridge,
                pricing: runtime,
                logging: runtime,
                timeout: deadline,
            },
            dispatch: Arc::new(Dispatch::new(
                vec![deployment],
                Arc::new(NoRules),
                Arc::new(TracingCallLog),
            )),
            calls,
            mock: MockSettings::default(),
            ids: Arc::<Runtime>::clone(&self.runtime),
            clock: Arc::<Runtime>::clone(&self.runtime),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            mcp: &NoMcpLoop,
            sleeper: runtime,
            stream_bytes: self.calls.executor.client.limits.body_bytes,
        })
    }
}

// A configured deployment can use the SDK model name as its id. Neither its mock nor its TLS overrides belong on the direct call.
fn direct_executor(server: &ChatExecutor) -> Result<ChatExecutor, SetupError> {
    let mut client = server.client.clone();
    client.deployments = Arc::new(BTreeMap::new());
    Ok(ChatExecutor {
        client,
        deployments: Vec::new(),
        mock: MockSettings::default(),
        mock_chat: server.mock_chat,
        mock_embedding: server.mock_embedding,
        vertex_dispatch_settings: server.vertex_dispatch_settings.clone(),
        vertex_chat: server.vertex_chat.as_ref().map(Arc::clone),
        bundled_catalog: Arc::clone(&server.bundled_catalog),
        catalog: server.catalog.clone(),
        random: Mutex::new(StdRng::try_from_rng(&mut SysRng)?),
        clock: server.clock,
        next_id: server.next_id,
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
    })
}
