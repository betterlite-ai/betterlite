use super::provider::{convert, error::bridge_error};
use crate::router_call::convert::ConvertError;
use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::{
    Settings,
    chains::{FallbackChainEntry, FallbackTarget},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::targets::apply_target;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericRequest,
    error::{FailureCause, GenericError},
};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use std::collections::BTreeSet;
use std::sync::Arc;

const BASES: [&str; 2] = ["api_base", "base_url"];
const CHAINS: [&str; 3] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
];

// The router's depth limit cannot bound a wide group or a large parameter value.
pub(super) struct Budget {
    pub(super) nodes: usize,
    pub(super) bytes: usize,
}

impl Budget {
    pub(super) fn charge(&mut self, value: &Json) -> Option<()> {
        self.nodes = self.nodes.checked_sub(1)?;
        match value {
            Json::Object(fields) => {
                for (key, item) in fields {
                    self.bytes = self.bytes.checked_sub(key.len())?;
                    self.charge(item)?;
                }
            }
            Json::List(items) => {
                for item in items {
                    self.charge(item)?;
                }
            }
            Json::Text(text) => self.bytes = self.bytes.checked_sub(text.len())?,
            Json::Number(number) => self.bytes = self.bytes.checked_sub(number.as_str().len())?,
            Json::Null | Json::Bool(_) => {}
        }
        Some(())
    }
}

pub(super) fn check_caller(args: &RequestMap) -> Result<(), ConvertError> {
    let mut budget = Budget {
        nodes: 1024,
        bytes: 0x0001_0000,
    };
    for field in CHAINS {
        if let Some(value) = args.get(field) {
            budget.charge(value).ok_or(ConvertError::Field {
                field,
                expected: "fallbacks totaling at most 1024 JSON values and 64 KiB of keys, strings and numbers",
            })?;
        }
    }
    check_overrides(args)
}

// Reject overrides before the first attempt, even in fallbacks that may never run.
fn check_overrides(args: &RequestMap) -> Result<(), ConvertError> {
    for field in BASES {
        if args.contains_key(field) {
            return Err(ConvertError::Field {
                field,
                expected: "set only in router configuration",
            });
        }
    }
    for field in CHAINS {
        if let Some(value) = args.get(field) {
            check_chain(value, field)?;
        }
    }
    Ok(())
}

fn check_chain(value: &Json, field: &'static str) -> Result<(), ConvertError> {
    let invalid = || ConvertError::Field {
        field,
        expected: "a fallback chain",
    };
    let entries = match value {
        Json::Null => return Ok(()),
        Json::List(entries) => entries,
        Json::Bool(_) | Json::Number(_) | Json::Object(_) | Json::Text(_) => return Err(invalid()),
    };
    let check = |target: &FallbackTarget| {
        let mut nested = RequestMap::new();
        apply_target(&mut nested, target).map_err(|_error| invalid())?;
        check_overrides(&nested)
    };
    for entry in entries {
        match convert(entry).map_err(|_error| invalid())? {
            FallbackChainEntry::Target(target) => check(&target)?,
            FallbackChainEntry::Group(groups) => groups.values().flatten().try_for_each(check)?,
        }
    }
    Ok(())
}

struct Guarded {
    configured: Arc<BTreeSet<String>>,
    provider: Executor,
}

pub(in crate::router_call) fn guard<'config, Maps>(
    entries: &mut [(String, Executor)],
    config: Maps,
    plans: &Settings,
) where
    Maps: IntoIterator<Item = &'config RequestMap>,
{
    let mut bases = BTreeSet::new();
    for params in config {
        for field in BASES {
            if let Some(Json::Text(base)) = params.get(field) {
                bases.insert(base.clone());
            }
        }
    }
    let chains = [
        &plans.fallbacks,
        &plans.context_window_fallbacks,
        &plans.content_policy_fallbacks,
    ];
    for entry in chains.into_iter().flatten() {
        match entry {
            FallbackChainEntry::Target(target) => trust_target(target, &mut bases),
            FallbackChainEntry::Group(groups) => {
                for target in groups.values().flatten() {
                    trust_target(target, &mut bases);
                }
            }
        }
    }
    let configured = Arc::new(bases);
    for (_, provider) in entries {
        *provider = Arc::new(Guarded {
            configured: Arc::clone(&configured),
            provider: Arc::clone(provider),
        });
    }
}

fn trust_target(target: &FallbackTarget, bases: &mut BTreeSet<String>) {
    if let FallbackTarget::Parameters(params) = target {
        for field in BASES {
            if let Some(base) = params.parameters.get(field).and_then(JsonValue::as_str) {
                bases.insert(base.to_owned());
            }
        }
    }
}

// Fallbacks can change merged arguments, so check each attempt at dispatch.
#[async_trait]
impl GenericCallExecutor for Guarded {
    async fn call(&self, request: GenericRequest) -> Answer {
        for field in BASES {
            match request.args.get(field) {
                None | Some(Json::Null) => {}
                Some(Json::Text(base)) if self.configured.contains(base) => {}
                Some(_) => {
                    return Err(GenericError::from(FailureCause::Argument {
                        key: field.to_owned(),
                        expected: "a configured destination",
                    }));
                }
            }
        }
        self.provider.call(request).await.map_err(bridge_error)
    }
}
