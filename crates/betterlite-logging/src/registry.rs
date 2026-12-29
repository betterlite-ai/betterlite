pub mod active;
pub mod catalog;
pub mod error;
pub mod identity;
pub mod live;
pub mod phases;
pub mod sink;
pub mod startup;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use indexmap::IndexMap;

use error::RegistryError;
use identity::CallbackIdentity;
use live::{LiveLoggers, registered_loggers};
use phases::{CallbackList, CallbackPhase, CallbackSelection};
use sink::{CallbackEvent, CallbackSink};

use crate::callback_config::{CallbackVars, FeatureFlags};
use crate::callback_logger::{CallbackLogger, resolver::LoggerResolver};
use crate::exporter_options::failure_counter::CallbackFailureCounter;
use crate::generic_api_logger::compat_callbacks::{CompatibleCallbacks, is_callback_compatible};

const GENERIC_API_LOGGER: &str = "GenericAPILogger";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    Registered,
    AlreadyRegistered,
    SkippedCapacity,
    NotBuilt,
}

struct Entry {
    identity: CallbackIdentity,
    sink: CallbackSink,
    lists: BTreeSet<CallbackList>,
    phases: BTreeSet<CallbackPhase>,
}

impl Entry {
    fn rebuild_phases(&mut self) {
        self.phases = self
            .lists
            .iter()
            .flat_map(|list| list.phases())
            .copied()
            .collect();
    }
}

pub struct CallbackRegistry {
    capacity: usize,
    entries: Vec<Entry>,
    lists: BTreeMap<CallbackList, Vec<CallbackIdentity>>,
    configured_vars: Vec<CallbackVars>,
    resolver: Option<Arc<dyn LoggerResolver>>,
    live: Option<Arc<dyn LiveLoggers>>,
}

impl CallbackRegistry {
    #[must_use]
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
            lists: BTreeMap::new(),
            configured_vars: Vec::new(),
            resolver: None,
            live: None,
        }
    }

    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn LoggerResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    // LiteLLM checks a list's capacity before it looks for the duplicate, so a full list skips
    #[must_use]
    pub fn register(
        &mut self,
        identity: CallbackIdentity,
        sink: CallbackSink,
        list: CallbackList,
    ) -> Registration {
        let count = self.lists.get(&list).map_or(0, Vec::len);
        if count >= self.capacity {
            tracing::warn!(
                callback = %identity.class_name,
                list = ?list,
                capacity = self.capacity,
                "callback skipped: the list is at capacity"
            );
            return Registration::SkippedCapacity;
        }
        let key = identity.key();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.identity.key() == key)
        {
            if !entry.lists.insert(list) {
                tracing::debug!(
                    callback = %entry.identity.class_name,
                    list = ?list,
                    "callback already registered in this list; keeping the first"
                );
                return Registration::AlreadyRegistered;
            }
            entry.rebuild_phases();
        } else {
            self.entries.push(Entry {
                identity: identity.clone(),
                sink,
                lists: BTreeSet::from([list]),
                phases: list.phases().iter().copied().collect(),
            });
        }
        self.lists.entry(list).or_default().push(identity);
        Registration::Registered
    }

    pub fn register_configured(
        &mut self,
        name: &str,
        vars: &CallbackVars,
        list: CallbackList,
        flags: FeatureFlags,
    ) -> Result<Registration, RegistryError> {
        catalog::validate_callback_vars(Some(name), vars, &self.configured_vars, flags)?;
        let Some(resolver) = &self.resolver else {
            return Err(RegistryError::UnavailableAdapter {
                name: name.to_owned(),
            });
        };
        let Some(logger) = resolver.resolve(name, &BTreeMap::new())? else {
            return Ok(Registration::NotBuilt);
        };
        let identity = CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::new(),
        };
        self.configured_vars.push(vars.clone());
        Ok(self.register(identity, CallbackSink::Logger(logger), list))
    }

    pub fn remove_from_list(&mut self, identity: &CallbackIdentity, list: CallbackList) -> bool {
        let key = identity.key();
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.identity.key() == key)
        else {
            return false;
        };
        if !entry.lists.remove(&list) {
            return false;
        }
        entry.rebuild_phases();
        let empty = entry.lists.is_empty();
        if empty {
            self.entries.retain(|stored| stored.identity.key() != key);
        }
        if let Some(order) = self.lists.get_mut(&list) {
            order.retain(|stored| stored.key() != key);
        }
        true
    }

    pub fn remove_class_from_list(&mut self, class_name: &str, list: CallbackList) -> usize {
        let Some(order) = self.lists.get_mut(&list) else {
            return 0;
        };
        let before = order.len();
        order.retain(|identity| identity.class_name != class_name);
        let removed = before.saturating_sub(order.len());
        if removed == 0 {
            return 0;
        }
        for entry in &mut self.entries {
            if entry.identity.class_name == class_name {
                entry.lists.remove(&list);
                entry.rebuild_phases();
            }
        }
        self.entries.retain(|entry| !entry.lists.is_empty());
        removed
    }

    #[must_use]
    pub fn select(&self) -> CallbackSelection {
        let mut selection = self.select_for_listing();
        let compatible = CompatibleCallbacks::embedded().unwrap_or_default();
        let has_webhook = active::active_loggers(self).iter().any(|logger| {
            let name = logger.callback_name();
            name == CallbackName::GenericApi.as_str() || is_callback_compatible(&compatible, name)
        });
        let visible = |name: &String| !has_webhook || name != GENERIC_API_LOGGER;
        selection.success.retain(visible);
        selection.failure.retain(visible);
        selection.success_and_failure.retain(visible);
        selection
    }

    #[must_use]
    pub fn select_for_listing(&self) -> CallbackSelection {
        let mut selection = CallbackSelection::default();
        for entry in &self.entries {
            let in_success = entry.phases.contains(&CallbackPhase::Success);
            let in_failure = entry.phases.contains(&CallbackPhase::Failure);
            // A webhook can share its configured alias with a different logger.
            let name = if let CallbackSink::Logger(logger) = &entry.sink
                && logger.callback_name() == CallbackName::GenericApi.as_str()
            {
                GENERIC_API_LOGGER.to_owned()
            } else {
                entry.identity.class_name.clone()
            };
            match (in_success, in_failure) {
                (true, true) => selection.success_and_failure.push(name),
                (true, false) => selection.success.push(name),
                (false, true) => selection.failure.push(name),
                (false, false) => {}
            }
        }
        for names in [
            &mut selection.success,
            &mut selection.failure,
            &mut selection.success_and_failure,
        ] {
            names.sort();
            names.dedup();
        }
        selection
    }

    pub fn deliver(&self, event: &CallbackEvent) {
        for entry in &self.entries {
            if !entry.phases.contains(&event.phase) {
                continue;
            }
            if let Err(error) = entry.sink.deliver(event) {
                tracing::warn!(
                    callback = %entry.identity.class_name,
                    %error,
                    "callback delivery failed"
                );
            }
        }
    }

    // LiteLLM's _handle_callback_failure counts through the first callback that has a failure counter
    #[must_use]
    pub fn failure_counter(&self) -> Option<&dyn CallbackFailureCounter> {
        let lists = [
            CallbackList::Callbacks,
            CallbackList::Success,
            CallbackList::Failure,
        ];
        for identity in lists.iter().flat_map(|list| self.list_identities(*list)) {
            let key = identity.key();
            let counting = self
                .entries
                .iter()
                .find(|entry| entry.identity.key() == key)
                .and_then(|entry| match &entry.sink {
                    CallbackSink::Logger(logger) => logger.failure_counter(),
                    CallbackSink::Tracing | CallbackSink::Channel(_) => None,
                });
            if let Some(counter) = counting {
                return Some(counter);
            }
        }
        None
    }

    #[must_use]
    pub fn loggers(&self, phase: CallbackPhase) -> Vec<Arc<dyn CallbackLogger>> {
        let mut loggers = registered_loggers(self, phase);
        if let Some(live) = &self.live {
            loggers.extend(live.loggers());
        }
        loggers
    }

    #[must_use]
    pub fn list_identities(&self, list: CallbackList) -> &[CallbackIdentity] {
        let Some(order) = self.lists.get(&list) else {
            return &[];
        };
        order
    }

    pub fn phase_identities(
        &self,
        phase: CallbackPhase,
    ) -> impl Iterator<Item = &CallbackIdentity> {
        self.entries
            .iter()
            .filter(move |entry| entry.phases.contains(&phase))
            .map(|entry| &entry.identity)
    }
}
