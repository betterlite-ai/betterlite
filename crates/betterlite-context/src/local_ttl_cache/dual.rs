use super::credential::CredentialIdentity;
use super::{
    CacheError, CacheLimits, CacheValue, DEFAULT_CAPACITY, DEFAULT_TTL, LocalTtlCache,
    MAX_VALUE_BYTES,
};
use betterlite_config::sections::local_ttl_cache::Settings;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use std::borrow::Cow;
use std::collections::{BTreeMap, BinaryHeap};
use std::fmt;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug)]
pub enum Ttl {
    Absent,
    Explicit(Option<f64>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum EventKind {
    Verbose,
    Error,
}

#[derive(Debug)]
pub struct CacheEvent {
    pub kind: EventKind,
    pub message: String,
}

#[derive(Clone)]
pub struct Diagnostics {
    pub redactor: Arc<Redactor>,
    pub emit: Arc<dyn Fn(CacheEvent) + Send + Sync>,
}

#[derive(Clone)]
pub struct DualLocalCache {
    pub memory: Arc<Mutex<LocalTtlCache>>,
    pub default_in_memory_ttl: Option<f64>,
    pub diagnostics: Diagnostics,
    pub scope: Option<CredentialIdentity>,
}

impl fmt::Debug for DualLocalCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DualLocalCache")
            .field("memory", &self.memory)
            .field("default_in_memory_ttl", &self.default_in_memory_ttl)
            .finish_non_exhaustive()
    }
}

impl DualLocalCache {
    pub fn with_clock(clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Result<Self, RedactionError> {
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
        Ok(Self::new(
            None,
            None,
            &Settings::default(),
            clock,
            Diagnostics {
                redactor: Arc::new(redactor),
                emit: Arc::new(|_event| {}),
            },
        ))
    }

    pub fn new(
        supplied: Option<Arc<Mutex<LocalTtlCache>>>,
        constructor_ttl: Option<f64>,
        settings: &Settings,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
        diagnostics: Diagnostics,
    ) -> Self {
        let memory = supplied.unwrap_or_else(|| {
            Arc::new(Mutex::new(LocalTtlCache {
                limits: CacheLimits {
                    capacity: DEFAULT_CAPACITY,
                    default_ttl: DEFAULT_TTL,
                    max_size_per_item: 1024,
                },
                item_byte_limit: Some(MAX_VALUE_BYTES),
                values: BTreeMap::new(),
                expiries: BTreeMap::new(),
                heap: BinaryHeap::new(),
                clock,
            }))
        });
        Self {
            memory,
            default_in_memory_ttl: constructor_ttl
                .filter(|ttl| *ttl != 0.0_f64)
                .or(settings.global_ttl),
            diagnostics,
            scope: None,
        }
    }

    #[must_use]
    pub fn scoped(&self, identity: CredentialIdentity) -> Self {
        Self {
            scope: Some(identity),
            ..self.clone()
        }
    }

    fn resolved_key<'key>(&self, key: &'key str) -> Cow<'key, str> {
        match &self.scope {
            Some(scope) => Cow::Owned(scope.cache_key(key)),
            None => Cow::Borrowed(key),
        }
    }

    pub fn set(&self, key: &str, value: CacheValue, ttl: Ttl) {
        let resolved = match ttl {
            Ttl::Absent => self.default_in_memory_ttl,
            Ttl::Explicit(explicit) => explicit,
        };
        let scoped = self.resolved_key(key);
        let result = self
            .memory
            .lock()
            .map_err(|_poisoned| CacheError::Unavailable)
            .and_then(|mut memory| memory.set(&scoped, value, resolved));
        if let Err(error) = result {
            self.event(EventKind::Verbose, "set cache", &error.to_string());
        }
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<CacheValue> {
        let scoped = self.resolved_key(key);
        let result = self
            .memory
            .lock()
            .map_err(|_poisoned| CacheError::Unavailable)
            .and_then(|mut memory| memory.get(&scoped));
        match result {
            Ok(value) => {
                let hit = value.filter(|cached| *cached != CacheValue::Null);
                self.event(
                    EventKind::Verbose,
                    "get cache: cache result",
                    "cached value",
                );
                hit
            }
            Err(error) => {
                self.event(
                    EventKind::Error,
                    "LiteLLM Cache: exception in get_cache",
                    &error.to_string(),
                );
                None
            }
        }
    }

    fn event(&self, kind: EventKind, message: &str, detail: &str) {
        let redacted = self
            .diagnostics
            .redactor
            .redact_structured_value(Some("cache_secret"), detail);
        (self.diagnostics.emit)(CacheEvent {
            kind,
            message: format!("{message}: {redacted}"),
        });
    }
}
