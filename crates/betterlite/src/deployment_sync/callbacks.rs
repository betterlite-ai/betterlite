use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::datadog_logging::settings::{DatadogInit, DatadogSettings};
use betterlite_logging::generic_api_logger::generic_settings::ENDPOINT_VARIABLE;
use betterlite_logging::registry::catalog::LoggerCatalog;
use betterlite_logging::registry::identity::CallbackIdentity;

use super::error::DeploymentSyncError;
use crate::lifespan::ports::Env;

// _DB_CONFIG_CALLBACK_EVENT_TYPES: the three litellm_settings keys and the events each one feeds
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallbackSetting {
    SuccessCallback,
    FailureCallback,
    Callbacks,
}

impl CallbackSetting {
    pub const ALL: [Self; 3] = [
        Self::SuccessCallback,
        Self::FailureCallback,
        Self::Callbacks,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SuccessCallback => "success_callback",
            Self::FailureCallback => "failure_callback",
            Self::Callbacks => "callbacks",
        }
    }

    // the list `existing_callbacks=getattr(litellm, setting_key)` reads before anything is added
    #[must_use]
    pub const fn existing_list(self) -> CallbackList {
        match self {
            Self::SuccessCallback => CallbackList::SuccessCallback,
            Self::FailureCallback => CallbackList::FailureCallback,
            Self::Callbacks => CallbackList::Callbacks,
        }
    }

    #[must_use]
    pub const fn events(self) -> &'static [CallbackEvent] {
        match self {
            Self::SuccessCallback => &[CallbackEvent::Success],
            Self::FailureCallback => &[CallbackEvent::Failure],
            Self::Callbacks => &[CallbackEvent::Success, CallbackEvent::Failure],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallbackEvent {
    Success,
    Failure,
}

// _CALLBACK_LIST_NAMES: the five module-level lists a database callback can land in
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallbackList {
    Callbacks,
    SuccessCallback,
    FailureCallback,
    AsyncSuccessCallback,
    AsyncFailureCallback,
}

// A list entry is a plain string or a built custom-logger class, and only the class satisfies an isinstance check
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallbackEntry {
    Name(String),
    Logger(CallbackIdentity),
}

// LiteLLM's module-level callback lists plus the logging_callback_manager operations the sync calls
pub trait CallbackLists: Send + Sync {
    fn entries(&self) -> Vec<(CallbackList, CallbackEntry)>;

    // add_litellm_success_callback, add_litellm_failure_callback and add_litellm_callback, without duplicates
    fn add_name(&self, list: CallbackList, name: &str);

    // _add_custom_logger_callback_to_specific_event: build the class for this event and remove the string it replaces
    fn add_custom_logger(&self, name: &str, event: CallbackEvent);

    fn add_from_environment(&self, name: CallbackName, event: CallbackEvent, _env: &Env) {
        self.add_custom_logger(name.as_str(), event);
    }

    // remove_callback_from_list_by_object(require_self=False)
    fn remove_entry(&self, list: CallbackList, entry: &CallbackEntry);

    // _restore_displaced_callback: append the entry when it is not already there
    fn restore_entry(&self, list: CallbackList, entry: &CallbackEntry);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Registration {
    added: Vec<(CallbackList, CallbackEntry)>,
    displaced: Vec<(CallbackList, CallbackEntry)>,
}

pub struct CallbackState {
    lists: Arc<dyn CallbackLists>,
    pub(crate) environment: Env,
    registrations: BTreeMap<(CallbackSetting, String), Registration>,
}

impl CallbackState {
    #[must_use]
    pub fn new(lists: Arc<dyn CallbackLists>) -> Self {
        Self {
            lists,
            environment: Env::new(),
            registrations: BTreeMap::new(),
        }
    }

    // _add_callbacks_from_db_config: stale entries are undone first, then every configured callback is registered again
    pub fn sync(
        &mut self,
        litellm_settings: Option<&JsonValue>,
    ) -> Result<(), DeploymentSyncError> {
        let configured = configured_callbacks(litellm_settings)?;
        let still_configured: BTreeSet<(CallbackSetting, String)> =
            configured.iter().cloned().collect();
        let stale: Vec<(CallbackSetting, String)> = self
            .registrations
            .keys()
            .filter(|key| !still_configured.contains(*key))
            .cloned()
            .collect();
        for key in stale {
            if let Some(registration) = self.registrations.remove(&key) {
                unregister(self.lists.as_ref(), &registration);
            }
        }
        let mut next = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for key in configured {
            if !seen.insert(key.clone()) {
                continue;
            }
            let previous = self.registrations.get(&key).cloned().unwrap_or_default();
            let registration = self.register(&key, previous);
            next.insert(key, registration);
        }
        self.registrations = next;
        Ok(())
    }

    fn register(
        &self,
        (setting, callback): &(CallbackSetting, String),
        previous: Registration,
    ) -> Registration {
        let before = self.lists.entries();
        if let Some(name) = CallbackName::from_name(callback) {
            for event in setting.events() {
                self.lists
                    .add_from_environment(name, *event, &self.environment);
            }
        } else {
            self.lists.add_name(setting.existing_list(), callback);
        }
        let after = self.lists.entries();
        let mut added = previous.added;
        added.extend(missing_from(&after, &before));
        let mut displaced = previous.displaced;
        displaced.extend(missing_from(&before, &after));
        Registration { added, displaced }
    }
}

// _entries_missing_from: (list, entry) pairs of `entries` whose identity is not in `others`
pub(crate) fn missing_from(
    entries: &[(CallbackList, CallbackEntry)],
    others: &[(CallbackList, CallbackEntry)],
) -> Vec<(CallbackList, CallbackEntry)> {
    entries
        .iter()
        .filter(|entry| !others.contains(entry))
        .cloned()
        .collect()
}

// _unregister_db_callback: the entries the registration added go, the entries it displaced come back
fn unregister(lists: &dyn CallbackLists, registration: &Registration) {
    for (list, entry) in &registration.added {
        lists.remove_entry(*list, entry);
    }
    for (list, entry) in &registration.displaced {
        lists.restore_entry(*list, entry);
    }
}

// _configured_db_callbacks: a value that is not a list configures nothing, and non-string entries are skipped
fn configured_callbacks(
    litellm_settings: Option<&JsonValue>,
) -> Result<Vec<(CallbackSetting, String)>, DeploymentSyncError> {
    let Some(value) = litellm_settings else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let JsonValue::Object(settings) = value else {
        return Err(DeploymentSyncError::NotAMapping {
            field: "litellm_settings",
        });
    };
    let mut configured = Vec::new();
    for setting in CallbackSetting::ALL {
        let Some(JsonValue::Array(entries)) = settings.get(setting.name()) else {
            continue;
        };
        for entry in entries {
            if let JsonValue::String(name) = entry {
                configured.push((setting, name.clone()));
            }
        }
    }
    Ok(configured)
}

// _add_custom_logger_callback_to_specific_event passes no usage cache to the server hooks.
macro_rules! catalog_loggers {
    ($($adapter:ident),+ $(,)?) => {
        pub(crate) fn initializes(name: CallbackName, env: &Env, catalog: &LoggerCatalog) -> bool {
            match name {
                CallbackName::AnthropicCacheControlHook | CallbackName::VectorStorePreCallHook
                | CallbackName::LitellmAgent | CallbackName::Prometheus => true,
                CallbackName::Datadog => DatadogSettings::resolve(&DatadogInit::default(), env).is_ok(),
                CallbackName::GenericApi => env.get(ENDPOINT_VARIABLE).is_some_and(|url| !url.is_empty()),
                CallbackName::DynamicRateLimiter | CallbackName::DynamicRateLimiterV3
                | CallbackName::SampleCallback | CallbackName::Rubrik | CallbackName::Sumologic
                | CallbackName::QualifireEval | CallbackName::Ramp | CallbackName::CompressionInterception => false,
                $(CallbackName::$adapter)|+ => matches!(catalog.resolve_logger(name.as_str()), Ok(Some(_))),
            }
        }
    };
}

catalog_loggers! {
    Agentops, Argilla, Arize, ArizePhoenix, Athina, AwsSqs, AzureSentinel, AzureStorage,
    Bitbucket, Braintrust, Clickhouse, Cloudzero, DatadogCostManagement, DatadogLlmObservability,
    DatadogMetrics, Deepeval, Dotprompt, Dynamodb, Focus, Galileo, GcsBucket, GcsPubsub, Gitlab,
    Greenscale, Helicone, Humanloop, Lago, Langfuse, LangfuseOtel, Langsmith, Langtrace, Levo,
    Literalai, Logfire, Lunary, Mavvrik, Mlflow, Newrelic, Openmeter, Opik, Otel, Pagerduty,
    Pointfive, Posthog, Promptlayer, ResendEmail, S3, S3V2, SendgridEmail, Sentry, Signoz, Slack,
    SmtpEmail, Supabase, Traceloop, Vantage, Wandb, WeaveOtel, Zerobus,
}
