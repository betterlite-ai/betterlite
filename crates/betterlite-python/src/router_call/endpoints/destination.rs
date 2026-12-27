use super::provider::convert;
use crate::router_call::convert::ConvertError;
use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::targets::apply_target;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericRequest,
    error::{FailureCause, GenericError},
};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use std::{collections::BTreeSet, sync::Arc};

const BASES: [&str; 2] = ["api_base", "base_url"];

// Reject caller overrides before the first attempt, even if a fallback is never taken.
// Decode the router's own chain type so group names never become request parameters.
pub(super) fn check_caller(args: &RequestMap) -> Result<(), ConvertError> {
    for field in BASES {
        if args.contains_key(field) {
            return Err(ConvertError::Field {
                field,
                expected: "set only in router configuration",
            });
        }
    }
    for field in [
        "fallbacks",
        "context_window_fallbacks",
        "content_policy_fallbacks",
    ] {
        let Some(value) = args.get(field) else {
            continue;
        };
        check_chain(value, field)?;
    }
    Ok(())
}

fn check_chain(value: &Json, field: &'static str) -> Result<(), ConvertError> {
    let invalid = || ConvertError::Field {
        field,
        expected: "a fallback chain",
    };
    let entries: Option<Vec<FallbackChainEntry>> = convert(value).map_err(|_error| invalid())?;
    for entry in entries.unwrap_or_default() {
        let targets = match entry {
            FallbackChainEntry::Target(target) => vec![target],
            FallbackChainEntry::Group(groups) => groups.into_values().flatten().collect(),
        };
        for target in targets {
            let mut nested = RequestMap::new();
            apply_target(&mut nested, &target).map_err(|_error| invalid())?;
            check_caller(&nested)?;
        }
    }
    Ok(())
}

struct Guarded {
    configured: Arc<BTreeSet<String>>,
    provider: Executor,
}

pub(in crate::router_call) fn guard<'config>(
    entries: &mut [(String, Executor)],
    settings: impl IntoIterator<Item = &'config RequestMap>,
) {
    let mut bases = BTreeSet::new();
    for params in settings {
        for field in BASES {
            if let Some(Json::Text(base)) = params.get(field) {
                bases.insert(base.clone());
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

// This runs on the final merged arguments of every attempt, including retries and
// fallback hops. An absent destination leaves resolution to trusted session defaults.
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
        self.provider.call(request).await
    }
}
