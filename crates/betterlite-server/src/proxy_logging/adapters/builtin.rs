mod cache_control;
mod iterations;
mod ports;
mod responses_id;
mod script;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;
use tokio::sync::OnceCell;

use self::cache_control::CacheControlCheck;
use self::iterations::MaxIterationsHandler;
use self::responses_id::ResponsesIDSecurity;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks, StreamingHooks,
};
use crate::guardrails::hook_execution::sensitive_route::SensitiveRouting;
use crate::proxy_logging::adapters::BuiltinProxyHook;
use crate::proxy_logging::adapters::prompt_cache::PromptCacheHook;
use crate::proxy_logging::adapters::skills::SkillsHook;
use crate::proxy_logging::session_hooks::{SensitiveRoutingHook, SessionBudgetHook, SessionHooks};
use crate::proxy_router::handle::RouterHandle;

pub(super) const PRE_CALL_OVERRIDES: HookOverrides = HookOverrides {
    apply_guardrail: false,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: false,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

pub struct BuiltinHookInputs {
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub router: Arc<RouterHandle>,
    pub agents: Arc<AgentRegistry>,
    pub environment: Arc<dyn EnvironmentLookup>,
    pub session_hooks: SessionHooks,
    pub skills_hook: Arc<SkillsHook>,
    pub prompt_cache_hook: PromptCacheHook,
}

pub struct BuiltinHooks {
    entries: BTreeMap<String, BuiltinProxyHook>,
    loggers: Vec<(CallbackIdentity, Arc<dyn CallbackLogger>)>,
    skills: Option<Arc<SkillsHook>>,
    routing: Option<Arc<dyn SensitiveRouting>>,
}

impl BuiltinHooks {
    #[must_use]
    pub(crate) const fn new(
        entries: BTreeMap<String, BuiltinProxyHook>,
        loggers: Vec<(CallbackIdentity, Arc<dyn CallbackLogger>)>,
        skills: Option<Arc<SkillsHook>>,
        routing: Option<Arc<dyn SensitiveRouting>>,
    ) -> Self {
        Self {
            entries,
            loggers,
            skills,
            routing,
        }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10341 reads the installed routing hook through this getter
    pub fn sensitive_routing(&self) -> Option<Arc<dyn SensitiveRouting>> {
        self.routing.as_ref().map(Arc::clone)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - ProxyLogging::skills_hook forwards to this getter
    pub(crate) fn skills_hook(&self) -> Option<Arc<SkillsHook>> {
        self.skills.as_ref().map(Arc::clone)
    }

    pub(crate) fn install_into(self, cell: &OnceCell<Self>) -> Result<(), RegistryError> {
        cell.set(self)
            .map_err(|_installed| RegistryError::UnavailableAdapter {
                name: String::from("builtin_hooks"),
            })
    }

    // ast-grep-ignore: no-one-line-functions - startup resolves every PROXY_HOOKS name through this accessor
    pub(crate) fn entry(&self, name: &str) -> Option<&BuiltinProxyHook> {
        self.entries.get(name)
    }

    fn register_loggers(&self, registry: &mut CallbackRegistry) {
        for (identity, logger) in &self.loggers {
            let sink = CallbackSink::Logger(Arc::clone(logger));
            let _registered = registry.register(identity.clone(), sink, CallbackList::Callbacks);
        }
    }

    pub(crate) fn register_installed(installed: Option<&Self>, registry: &mut CallbackRegistry) {
        if let Some(hooks) = installed {
            hooks.register_loggers(registry);
        }
    }
}

struct SessionObjects {
    budget_callback: Arc<dyn ProxyCallback>,
    budget_logger: Arc<dyn CallbackLogger>,
    routing_callback: Arc<dyn ProxyCallback>,
    routing_object: Arc<dyn SensitiveRouting>,
}

struct PromptCacheObjects {
    callback: Arc<dyn ProxyCallback>,
    logger: Arc<dyn CallbackLogger>,
}

fn session_objects(hooks: &SessionHooks) -> SessionObjects {
    let budget_callback: Arc<dyn ProxyCallback> =
        Arc::<SessionBudgetHook>::clone(&hooks.session_budget);
    let budget_logger: Arc<dyn CallbackLogger> =
        Arc::<SessionBudgetHook>::clone(&hooks.session_budget);
    let routing_callback: Arc<dyn ProxyCallback> =
        Arc::<SensitiveRoutingHook>::clone(&hooks.sensitive_routing);
    let routing_object: Arc<dyn SensitiveRouting> =
        Arc::<SensitiveRoutingHook>::clone(&hooks.sensitive_routing);
    SessionObjects {
        budget_callback,
        budget_logger,
        routing_callback,
        routing_object,
    }
}

fn prompt_cache_objects(hook: PromptCacheHook) -> PromptCacheObjects {
    let shared = Arc::new(hook);
    let callback: Arc<dyn ProxyCallback> = Arc::<PromptCacheHook>::clone(&shared);
    let logger: Arc<dyn CallbackLogger> = Arc::<PromptCacheHook>::clone(&shared);
    PromptCacheObjects { callback, logger }
}

fn logger_identity(logger: &dyn CallbackLogger) -> CallbackIdentity {
    CallbackIdentity {
        class_name: logger.callback_name().to_owned(),
        attributes: IndexMap::new(),
    }
}

fn hook_loggers(
    sessions: &SessionObjects,
    prompt_cache: &PromptCacheObjects,
) -> Vec<(CallbackIdentity, Arc<dyn CallbackLogger>)> {
    vec![
        (
            logger_identity(sessions.budget_logger.as_ref()),
            Arc::clone(&sessions.budget_logger),
        ),
        (
            logger_identity(prompt_cache.logger.as_ref()),
            Arc::clone(&prompt_cache.logger),
        ),
    ]
}

fn entry(callback: Arc<dyn ProxyCallback>) -> BuiltinProxyHook {
    let factory = move |_cache: &Arc<DualCache<LocalMemoryOps>>| -> Arc<dyn ProxyCallback> {
        Arc::clone(&callback)
    };
    Arc::new(factory)
}

fn proxy_entries(
    callbacks: [(&str, Arc<dyn ProxyCallback>); 7],
) -> BTreeMap<String, BuiltinProxyHook> {
    let mut entries = BTreeMap::new();
    for (name, callback) in callbacks {
        let _previous = entries.insert(name.to_owned(), entry(callback));
    }
    entries
}

fn max_iterations_handler(
    usage_cache: Arc<DualCache<LocalMemoryOps>>,
    router: Arc<RouterHandle>,
    agents: Arc<AgentRegistry>,
    environment: &dyn EnvironmentLookup,
) -> Arc<dyn ProxyCallback> {
    Arc::new(MaxIterationsHandler::new(
        usage_cache,
        router,
        agents,
        environment,
    ))
}

fn hook_entries(
    sessions: &SessionObjects,
    prompt_cache: &PromptCacheObjects,
    callbacks: [Arc<dyn ProxyCallback>; 4],
) -> BTreeMap<String, BuiltinProxyHook> {
    let [cache_control, responses_id, max_iterations, skills_callback] = callbacks;
    proxy_entries([
        ("cache_control_check", cache_control),
        ("responses_id_security", responses_id),
        ("litellm_skills", skills_callback),
        ("max_iterations_limiter", max_iterations),
        (
            "max_budget_per_session_limiter",
            Arc::clone(&sessions.budget_callback),
        ),
        (
            "sensitive_data_routing",
            Arc::clone(&sessions.routing_callback),
        ),
        (
            "prompt_cache_prediction",
            Arc::clone(&prompt_cache.callback),
        ),
    ])
}

#[must_use]
pub fn builtin_hooks(inputs: BuiltinHookInputs) -> BuiltinHooks {
    let BuiltinHookInputs {
        usage_cache,
        router,
        agents,
        environment,
        session_hooks,
        skills_hook,
        prompt_cache_hook,
    } = inputs;
    let sessions = session_objects(&session_hooks);
    let prompt_cache = prompt_cache_objects(prompt_cache_hook);
    let cache_control: Arc<dyn ProxyCallback> = Arc::new(CacheControlCheck);
    let responses_id: Arc<dyn ProxyCallback> = Arc::new(ResponsesIDSecurity);
    let max_iterations = max_iterations_handler(usage_cache, router, agents, environment.as_ref());
    let skills_callback: Arc<dyn ProxyCallback> = Arc::<SkillsHook>::clone(&skills_hook);
    let entries = hook_entries(
        &sessions,
        &prompt_cache,
        [cache_control, responses_id, max_iterations, skills_callback],
    );
    let loggers = hook_loggers(&sessions, &prompt_cache);
    BuiltinHooks::new(
        entries,
        loggers,
        Some(skills_hook),
        Some(sessions.routing_object),
    )
}
