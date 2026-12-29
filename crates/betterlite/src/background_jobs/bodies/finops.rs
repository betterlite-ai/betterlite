use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::callback_settings::Settings as CallbackSettings;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::callback_settings::names::CallbackName::{Dynamodb, Openmeter};
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_logging::finops::metering::clock::UtcClock;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_server::proxy_logging::startup::PROXY_HOOKS;
use betterlite_server::routing::router_observations::SUCCESS_CALLBACK_NAME;
use betterlite_server::spend::callbacks::logger::CALLBACK_NAME as COST_TRACKER;
use betterlite_server_inference::shadow_eval_logger::logger::SHADOW_EVAL_CALLBACK_NAME;
use betterlite_server_spend::finops::cloudzero::schedule::CloudZeroLogger;
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use betterlite_server_spend::finops::focus::export::FocusEngineFactory;
use betterlite_server_spend::finops::focus::export_schedule::{
    FocusPodLock, RegisteredFocusLogger,
};
use betterlite_server_spend::finops::mavvrik::export::{
    MavvrikEngineFactory, MavvrikFocusLogger, MavvrikLoggerDeps,
};
use betterlite_server_spend::finops::mavvrik::schedule::{
    MavvrikLazyInit, RegisteredMavvrikLogger,
};
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::callbacks::CallbackList::{
    AsyncFailureCallback, AsyncSuccessCallback, Callbacks, FailureCallback, SuccessCallback,
};
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackSetting,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

mod capture;
pub mod engines;
mod loggers;
pub mod setup;
mod tests;

pub type GeneralCapacity = Arc<dyn Fn() -> bool + Send + Sync>;
pub type CallbackNames = Arc<dyn Fn() -> BoxFuture<'static, ExportCallbacks> + Send + Sync>;

pub struct FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory,
    MavvrikF: MavvrikEngineFactory,
{
    pub database: DatabaseHandle,
    pub cipher: Arc<DbCipher>,
    pub vantage_loggers: Arc<VantageLoggers>,
    pub names: CallbackNames,
    pub general_has_room: GeneralCapacity,
    pub cloudzero_loggers: Mutex<Vec<Arc<CloudZeroLogger<Sender, Time>>>>,
    pub focus_loggers: Mutex<Vec<RegisteredFocusLogger<FocusF>>>,
    pub mavvrik_loggers: Vec<RegisteredMavvrikLogger<MavvrikF>>,
    pub focus_factory: FocusF,
    pub mavvrik_factory: MavvrikF,
    pub environment: BTreeMap<String, String>,
    pub clock: Arc<dyn UtcClock>,
    pub pod_lock: Option<Arc<dyn FocusPodLock>>,
    pub tasks: TaskTracker,
    pub cloudzero_transport: Sender,
    pub cloudzero_clock: Time,
    pub timezone_database: TimeZoneDatabase,
    pub lease: Option<Arc<dyn UsageExportLease>>,
}

impl<FocusF, MavvrikF, Sender, Time> MavvrikLazyInit<MavvrikF>
    for FinopsExports<FocusF, MavvrikF, Sender, Time>
where
    FocusF: FocusEngineFactory + Clone + 'static,
    FocusF::Engine: 'static,
    MavvrikF: MavvrikEngineFactory + Clone + 'static,
    MavvrikF::Engine: 'static,
    Sender: BillingTransport + Clone + Send + Sync + 'static,
    Time: Clock + Clone + 'static,
{
    fn initialize(&self, _logging_integration: &str) -> Option<Arc<MavvrikFocusLogger<MavvrikF>>> {
        let deps = MavvrikLoggerDeps {
            clock: Arc::clone(&self.clock),
            pod_lock: self.pod_lock.as_ref().map(Arc::clone),
            tasks: self.tasks.clone(),
        };
        match MavvrikFocusLogger::new(&self.environment, self.mavvrik_factory.clone(), deps) {
            Ok(logger) => Some(Arc::new(logger)),
            Err(error) => {
                tracing::error!(%error, "the Mavvrik FOCUS export logger could not be created");
                None
            }
        }
    }
}

pub struct ExportCallbacks {
    names: Vec<String>,
}

impl ExportCallbacks {
    #[must_use]
    pub fn resolve(settings: &SettingsStore) -> Self {
        let callbacks = settings.get("callbacks");
        let names = match callbacks {
            Some(JsonValue::String(name)) => vec![name.clone()],
            Some(JsonValue::Array(entries)) => entries
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect(),
            None
            | Some(
                JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_),
            ) => Vec::new(),
        };
        Self { names }
    }
}

// The logging registry aliases sync and async events. Vantage needs each list's own admission decision.
#[derive(Clone)]
pub struct Memberships {
    limit: usize,
    entries: Vec<(CallbackList, CallbackEntry)>,
    requested: Vec<CallbackList>,
}

impl Memberships {
    #[must_use]
    pub fn from_yaml(settings: &CallbackSettings, router: Option<&[&'static str]>) -> Self {
        let mut lists = Self {
            limit: settings.max_callbacks,
            entries: Vec::new(),
            requested: Vec::new(),
        };
        let mut accepted = Vec::new();
        let limiter = "_PROXY_VirtualKeyModelMaxBudgetLimiter";
        if lists.has_room(Callbacks) {
            lists.add(Callbacks, logger_entry(limiter));
            accepted.push((CallbackSetting::Callbacks, limiter));
        }
        let generic = loggers::generic_loggers(settings);
        for (setting, names) in [
            (CallbackSetting::SuccessCallback, &settings.success_callback),
            (CallbackSetting::FailureCallback, &settings.failure_callback),
            (CallbackSetting::Callbacks, &settings.callbacks),
        ] {
            for name in names.iter().map(String::as_str) {
                let alias = generic.get(name);
                let key = alias.map_or(name, String::as_str);
                let general = setting == CallbackSetting::Callbacks;
                let entry = match (general, alias) {
                    (true, Some(_)) => logger_entry(&format!("generic_api/{name}")),
                    (false, None) => CallbackEntry::Name(name.to_owned()),
                    (true, None) | (false, Some(_)) => logger_entry(key),
                };
                if setting == CallbackSetting::SuccessCallback
                    && matches!(CallbackName::from_name(name), Some(Openmeter | Dynamodb))
                {
                    lists.add(AsyncSuccessCallback, entry);
                } else if lists.add(setting.existing_list(), entry)
                    && (general || CallbackName::from_name(key).is_some())
                {
                    accepted.push((setting, key));
                }
            }
        }
        lists.expand(accepted, router);
        lists
    }

    fn expand(&mut self, mut names: Vec<(CallbackSetting, &str)>, router: Option<&[&'static str]>) {
        // Router construction follows load_config, before cost_tracking and ProxyLogging.startup_event.
        if router.is_some() {
            self.event(SUCCESS_CALLBACK_NAME, CallbackEvent::Success, true);
            let failure = "deployment_callback_on_failure";
            self.event(failure, CallbackEvent::Failure, true);
        }
        self.add(AsyncSuccessCallback, logger_entry(COST_TRACKER));
        let builtins = router
            .unwrap_or_default()
            .iter()
            .copied()
            .chain([COST_TRACKER, SHADOW_EVAL_CALLBACK_NAME])
            .chain(PROXY_HOOKS.map(|(hook, _)| hook))
            .chain(["ServiceLogging"]);
        for name in builtins {
            if self.has_room(Callbacks) {
                self.add(Callbacks, logger_entry(name));
                names.push((CallbackSetting::Callbacks, name));
            }
        }
        // General loggers fan out before the event names are expanded, regardless of YAML order.
        names.sort_by_key(|(setting, _)| *setting != CallbackSetting::Callbacks);
        for (setting, name) in names {
            if name == VANTAGE_CALLBACK {
                self.requested.push(setting.existing_list());
            }
            for &event in setting.events() {
                self.event(name, event, setting == CallbackSetting::Callbacks);
            }
        }
    }

    fn add(&mut self, list: CallbackList, entry: CallbackEntry) -> bool {
        // initialize_callbacks_on_proxy extends the general YAML list directly, before fan-out.
        let item = (list, entry);
        if (list != Callbacks && !self.has_room(list)) || self.entries.contains(&item) {
            return false;
        }
        self.entries.push(item);
        true
    }

    fn has_room(&self, list: CallbackList) -> bool {
        let count = self.entries.iter().filter(|(key, _)| *key == list).count();
        if count >= self.limit {
            tracing::warn!(?list, count, limit = self.limit, "callback list is full");
            return false;
        }
        true
    }

    fn event(&mut self, name: &str, event: CallbackEvent, general: bool) {
        let pair = event_lists(event);
        let logger = logger_entry(name);
        let present = self
            .entries
            .iter()
            .any(|(list, item)| pair.contains(list) && item == &logger);
        if !general && present {
            return;
        }
        for list in pair {
            self.add(list, logger.clone());
        }
        // The name still occupies its slot while LiteLLM tries to insert the instance.
        let displaced = CallbackEntry::Name(name.to_owned());
        if !general {
            self.entries
                .retain(|(list, item)| !pair.contains(list) || item != &displaced);
        }
    }

    fn vantage_lists(&self) -> Vec<VantageCallbackList> {
        let logger = logger_entry(VANTAGE_CALLBACK);
        self.entries
            .iter()
            .filter_map(|(list, item)| (item == &logger).then_some(vantage_list(*list)))
            .collect()
    }
}

fn logger_entry(name: &str) -> CallbackEntry {
    CallbackEntry::Logger(CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    })
}

const fn event_lists(event: CallbackEvent) -> [CallbackList; 2] {
    match event {
        CallbackEvent::Success => [SuccessCallback, AsyncSuccessCallback],
        CallbackEvent::Failure => [FailureCallback, AsyncFailureCallback],
    }
}

const fn vantage_list(list: CallbackList) -> VantageCallbackList {
    match list {
        Callbacks => VantageCallbackList::Callbacks,
        SuccessCallback => VantageCallbackList::Success,
        FailureCallback => VantageCallbackList::Failure,
        AsyncSuccessCallback => VantageCallbackList::AsyncSuccess,
        AsyncFailureCallback => VantageCallbackList::AsyncFailure,
    }
}
