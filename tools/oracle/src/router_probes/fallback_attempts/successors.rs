use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::attempts::run_async_fallback;
use betterlite_router::fallback_attempts::engine::{ChainHop, FailedHop, FallbackSuccessors, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata;
use betterlite_router::fallback_attempts::targets::has_client_fallback_format;
use betterlite_router::fallback_plans::chains::{ProviderNames, resolve_for_lookup_groups};
use betterlite_router::fallback_plans::groups::fallback_lookup_groups;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use rand::Rng;
use serde_json::Error as JsonError;

// the ordinary chain resolver B399's common_utils stands in for: lookup groups, then the failed chain
pub(super) struct Ordinary {
    pub(super) chains: Vec<FallbackChainEntry>,
}

#[async_trait]
impl FallbackSuccessors for Ordinary {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let Some(targets) =
            self.targets(failed.request, failed.group.as_deref(), walk.run.names)?
        else {
            return Err(failed.error);
        };
        let chain: Vec<&FallbackTarget> = targets.iter().collect();
        run_async_fallback(
            source,
            self,
            ChainHop {
                failed,
                chain: &chain,
            },
            walk,
            random,
        )
        .await
    }
}

impl Ordinary {
    // kwargs.get("fallbacks", self.fallbacks), then the client format or the lookup-group chain
    fn targets(
        &self,
        request: &JsonMap,
        group: Option<&str>,
        names: &ProviderNames<'_>,
    ) -> Result<Option<Vec<FallbackTarget>>, FallbackError> {
        let requested = requested_fallbacks(request);
        if let Some(items) = requested {
            if has_client_fallback_format(Some(items)) {
                let encoded =
                    serde_json::to_value(items).map_err(|error| invalid_fallbacks(&error))?;
                let client_targets = serde_json::from_value::<Vec<FallbackTarget>>(encoded)
                    .map_err(|error| invalid_fallbacks(&error))?;
                return Ok(Some(client_targets));
            }
        }
        let parsed_chains = match requested {
            Some(items) => {
                let encoded =
                    serde_json::to_value(items).map_err(|error| invalid_fallbacks(&error))?;
                Some(
                    serde_json::from_value::<Vec<FallbackChainEntry>>(encoded)
                        .map_err(|error| invalid_fallbacks(&error))?,
                )
            }
            None => None,
        };
        let chains = parsed_chains.as_deref().unwrap_or(&self.chains);
        let state = metadata::request_metadata(request);
        let lookup = fallback_lookup_groups(&state, group);
        let Some(found) = resolve_for_lookup_groups(chains, &lookup, names) else {
            return Ok(None);
        };
        Ok(Some(found.targets.into_iter().cloned().collect()))
    }
}

// a list the request carries replaces the configured chain entirely
fn requested_fallbacks(request: &JsonMap) -> Option<&[Json]> {
    match request.get("fallbacks") {
        Some(Json::List(items)) => Some(items),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            None
        }
    }
}

fn invalid_fallbacks(_error: &JsonError) -> FallbackError {
    FallbackError::InvalidField {
        field: String::from("fallbacks"),
        expected: "model names or parameter objects",
    }
}
