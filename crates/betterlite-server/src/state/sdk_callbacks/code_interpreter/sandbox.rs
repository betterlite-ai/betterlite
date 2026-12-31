use std::collections::{BTreeMap, HashMap};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::sandbox::ContainerHandle;
use betterlite_models::sandbox_dispatch::SandboxToolEntry;
use betterlite_openai::code_execution_records::container_extraction::container_id;
use betterlite_openai::sandbox_lifecycle::lifecycle::{Container, SandboxConfig, SandboxRegistry};
use betterlite_openai::sandbox_lifecycle::resolution::{
    SandboxToolParams, SandboxToolRegistry, ToolFields,
};
use betterlite_provider::e2b::E2bSandbox;
use betterlite_provider::e2b::transport::ProxiedSandboxHttp;
use betterlite_provider::opensandbox::helpers::{MonotonicClock, OpenSandbox};
use betterlite_provider::opensandbox::transport::ProxiedOpenSandboxHttp;
use betterlite_provider::sandbox_dispatch::error::SandboxLifecycleError;
use betterlite_provider::sandbox_dispatch::lifecycle::SandboxDispatch;
use betterlite_provider::sandbox_dispatch::registry::{
    SandboxTool, SandboxToolRegistry as ConfiguredTools,
};
use betterlite_provider::sandbox_dispatch::request::{
    CreateSandbox, DeleteSandbox, RunCode, SandboxCall, SandboxContainer, SandboxContainerRef,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use secrecy::ExposeSecret;
use serde::Serialize;
use thiserror::Error;
use tokio::time::Instant;

type Dispatch = SandboxDispatch<
    E2bSandbox<ProxiedSandboxHttp, BTreeMap<String, String>>,
    OpenSandbox<ProxiedOpenSandboxHttp, BTreeMap<String, String>, MonotonicClock>,
>;

#[derive(Debug, Error)]
pub enum InterceptionSandboxError {
    #[error(transparent)]
    Dispatch(#[from] Box<SandboxLifecycleError>),
    #[error("the sandbox container could not be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the sandbox container was not created by this gateway")]
    UnknownContainer,
}

// The proxy never passes a sandbox_config object: `None::<NoSandboxConfig>`; no value exists, so a mutant of its bodies never runs
pub enum NoSandboxConfig {}

impl SandboxConfig for NoSandboxConfig {
    type Error = InterceptionSandboxError;

    #[cfg_attr(test, mutants::skip)]
    fn create(&self) -> impl Future<Output = Result<Container, Self::Error>> + Send {
        ready(Ok(Container::Null))
    }

    #[cfg_attr(test, mutants::skip)]
    fn run(
        &self,
        _container: &Container,
        _code: &str,
    ) -> impl Future<Output = Result<Container, Self::Error>> + Send {
        ready(Ok(Container::Null))
    }

    #[cfg_attr(test, mutants::skip)]
    fn delete(
        &self,
        _container: &Container,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(Ok(()))
    }
}

// LiteLLM's acreate_sandbox, arun_code and adelete_sandbox, keeping each created container's tokens by its id
pub struct DispatchRegistry {
    dispatch: Arc<Dispatch>,
    containers: Arc<Mutex<HashMap<String, SandboxContainer>>>,
    pub(crate) deletion: Option<OnceLock<(SandboxToolParams, Container)>>,
}

impl DispatchRegistry {
    #[must_use]
    pub fn new(client: &ProxiedClient, environment: &BTreeMap<String, String>) -> Self {
        Self {
            dispatch: Arc::new(SandboxDispatch {
                e2b: E2bSandbox {
                    http: ProxiedSandboxHttp {
                        client: client.clone(),
                    },
                    environment: environment.clone(),
                },
                opensandbox: OpenSandbox {
                    http: ProxiedOpenSandboxHttp {
                        client: client.clone(),
                    },
                    environment: environment.clone(),
                    clock: MonotonicClock {
                        origin: Instant::now(),
                    },
                },
            }),
            containers: Arc::default(),
            deletion: None,
        }
    }

    pub(crate) fn defer_delete(&self) -> Self {
        Self {
            dispatch: Arc::clone(&self.dispatch),
            containers: Arc::clone(&self.containers),
            deletion: Some(OnceLock::new()),
        }
    }

    fn created(&self, container: &Container) -> Result<SandboxContainer, InterceptionSandboxError> {
        let id = container_id(container);
        let containers = self
            .containers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let found = id.as_ref().and_then(|key| containers.get(key)).cloned();
        drop(containers);
        found.ok_or(InterceptionSandboxError::UnknownContainer)
    }
}

fn sandbox_call<'call>(
    params: &'call SandboxToolParams,
    kwargs: &'call IndexMap<String, Json>,
) -> SandboxCall<'call> {
    SandboxCall {
        provider: &params.sandbox_provider,
        api_key: params.api_key.as_ref(),
        kwargs,
        logging: None,
    }
}

impl SandboxRegistry for DispatchRegistry {
    type Error = InterceptionSandboxError;

    async fn create(&self, params: &SandboxToolParams) -> Result<Container, Self::Error> {
        let kwargs = IndexMap::new();
        let mut request = CreateSandbox {
            call: sandbox_call(params, &kwargs),
            api_base: params.api_base.as_deref(),
            template: None,
            timeout: None,
            allow_internet_access: None,
            metadata: None,
            env_vars: None,
            resource_limits: None,
            resource_requests: None,
            entrypoint: None,
            network_policy: None,
            secure_access: false,
            use_server_proxy: false,
            ready_timeout: None,
            poll_interval: None,
        };
        let created = self
            .dispatch
            .acreate_sandbox(&mut request)
            .await
            .map_err(Box::new)?;
        let handle: &ContainerHandle = match &created {
            SandboxContainer::E2b(handle) => handle,
            SandboxContainer::OpenSandbox(sandbox) => &sandbox.container,
        };
        let container = serde_json::to_value(handle)?;
        let id = handle.id.clone();
        let mut containers = self
            .containers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        containers.insert(id, created);
        drop(containers);
        Ok(container)
    }

    // LiteLLM's interceptor passes only the api key to arun_code, never the tool's api_base
    async fn run(
        &self,
        params: &SandboxToolParams,
        container: &Container,
        code: &str,
    ) -> Result<Container, Self::Error> {
        let created = self.created(container)?;
        let kwargs = IndexMap::new();
        let mut request = RunCode {
            call: sandbox_call(params, &kwargs),
            container: SandboxContainerRef::Container(&created),
            code,
            api_base: None,
            env_vars: None,
            language: None,
            use_server_proxy: false,
            ready_timeout: None,
            poll_interval: None,
        };
        let result = self
            .dispatch
            .arun_code(&mut request)
            .await
            .map_err(Box::new)?;
        Ok(serde_json::to_value(&result)?)
    }

    async fn delete(
        &self,
        params: &SandboxToolParams,
        container: &Container,
    ) -> Result<(), Self::Error> {
        if let Some(pending) = &self.deletion {
            pending.get_or_init(|| (params.clone(), container.clone()));
            return Ok(());
        }
        let created = self.created(container)?;
        let kwargs = IndexMap::new();
        let mut request = DeleteSandbox {
            call: sandbox_call(params, &kwargs),
            container: SandboxContainerRef::Container(&created),
            api_base: params.api_base.as_deref(),
        };
        self.dispatch
            .adelete_sandbox(&mut request)
            .await
            .map_err(Box::new)?;
        let mut containers = self
            .containers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = container_id(container) {
            containers.remove(&id);
        }
        drop(containers);
        Ok(())
    }
}

// The fields LiteLLM's resolve_sandbox_tool answers with for a registered tool
#[derive(Serialize)]
struct ToolAnswer<'tool> {
    sandbox_provider: &'tool str,
    api_key: Option<&'tool str>,
    api_base: Option<&'tool str>,
}

// LiteLLM's sandbox_tools registry: the top-level sandbox_tools list with its os.environ references read
pub struct ToolRegistry {
    pub entries: Vec<SandboxToolEntry>,
    pub secrets: Arc<SecretLookup>,
    pub environment: BTreeMap<String, String>,
}

impl ToolRegistry {
    // the references read through the async lookup before the sandbox provider looks a tool up
    pub async fn resolved(&self) -> ResolvedTools {
        let tools = ConfiguredTools::resolve_tool_entries(
            &self.entries,
            &self.secrets,
            &self.environment,
        )
        .await
        .inspect_err(|error| {
            tracing::error!(%error, "CodeInterpreterInterception: the sandbox tools could not be read");
        })
        .unwrap_or_default();
        ResolvedTools { tools }
    }
}

// the registered tools with their secrets read, which the sync tool lookup answers from
pub struct ResolvedTools {
    tools: BTreeMap<String, SandboxTool>,
}

impl SandboxToolRegistry for ResolvedTools {
    fn resolve(&self, sandbox_tool_name: &str) -> Option<ToolFields> {
        let tool = self.tools.get(sandbox_tool_name)?;
        let answer = ToolAnswer {
            sandbox_provider: &tool.provider,
            api_key: tool.api_key.as_ref().map(ExposeSecret::expose_secret),
            api_base: tool.api_base.as_deref(),
        };
        serde_json::to_value(&answer)
            .and_then(serde_json::from_value)
            .inspect_err(|error| {
                tracing::error!(%error, "CodeInterpreterInterception: the sandbox tool could not be encoded");
            })
            .ok()
    }
}
