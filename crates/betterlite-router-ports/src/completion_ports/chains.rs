use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::targets::{
    has_client_fallback_format, target_model_group,
};
use betterlite_router::fallback_categories::contracts::{
    FallbackChain, FallbackTarget as PolicyTarget,
};
use betterlite_router::fallback_plans::attempts::{AttemptedTargets, has_unattempted_targets};
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::fallback_plans::plan::resolve_chain;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};

use super::error_classes::context;

// The three chains one request walks; None is a chain the request and the router both leave unset.
pub(super) struct ParsedChains {
    pub(super) fallbacks: Option<Vec<FallbackChainEntry>>,
    pub(super) context_window: Option<Vec<FallbackChainEntry>>,
    pub(super) content_policy: Option<Vec<FallbackChainEntry>>,
    pub(super) client_format: bool,
    // The engine pops the raw flag and can only stamp it when a metadata bucket exists.
    pub(super) disabled: bool,
}

impl ParsedChains {
    pub(super) fn new(run: &FallbackRun) -> Result<Self, RouterError> {
        Ok(Self {
            fallbacks: parse_chain("fallbacks", &run.fallbacks)?,
            context_window: parse_chain("context_window_fallbacks", &run.context_window_fallbacks)?,
            content_policy: parse_chain("content_policy_fallbacks", &run.content_policy_fallbacks)?,
            client_format: matches!(
                &run.fallbacks,
                Json::List(entries) if has_client_fallback_format(Some(entries))
            ),
            disabled: matches!(run.request.get("disable_fallbacks"), Some(Json::Bool(true))),
        })
    }

    // the client-side fallbacks, run in order as their own targets
    pub(super) fn client_targets(&self) -> Vec<FallbackTarget> {
        let entries = self.fallbacks.iter().flatten();
        entries
            .filter_map(|entry| match entry {
                FallbackChainEntry::Target(target) => Some(target.clone()),
                FallbackChainEntry::Group(_) => None,
            })
            .collect()
    }
}

// a fallback list is typed list | None, so any other value is the caller's error, named by its field
pub(super) fn parse_chain(
    field: &str,
    value: &Json,
) -> Result<Option<Vec<FallbackChainEntry>>, RouterError> {
    if matches!(value, Json::Null) {
        return Ok(None);
    }
    let text = serde_json::to_string(value)?;
    serde_json::from_str::<Vec<FallbackChainEntry>>(&text)
        .map(Some)
        .map_err(|error| {
            let message = format!("{field} is not a valid fallback list: {error}");
            RouterError::from(ErrorClass::BadRequest(Box::new(
                ResponseDetails::<400>::from(context(message, None, Some(""))),
            )))
        })
}

pub(super) struct Found<'chain> {
    pub(super) targets: Vec<&'chain FallbackTarget>,
    decided: Vec<PolicyTarget>,
    has_unattempted: bool,
}

pub(super) enum ChainState<'chain> {
    Absent,
    Unresolved,
    Resolved(Found<'chain>),
}

impl ChainState<'_> {
    pub(super) fn chain(&self) -> FallbackChain<'_> {
        match self {
            Self::Absent => FallbackChain::Absent,
            Self::Unresolved => FallbackChain::Unresolved,
            Self::Resolved(found) => FallbackChain::Resolved {
                targets: &found.decided,
                has_unattempted: found.has_unattempted,
            },
        }
    }

    // has_unattempted_fallback_target: a request no walk stamped has tried nothing, so a resolved chain counts
    pub(super) fn attempted_by(mut self, attempted: Option<&AttemptedTargets>) -> Self {
        if let Self::Resolved(found) = &mut self {
            found.has_unattempted =
                attempted.is_none_or(|keys| has_unattempted_targets(&found.targets, keys));
        }
        self
    }

    pub(super) fn decided(&self) -> &[PolicyTarget] {
        match self {
            Self::Resolved(found) => &found.decided,
            Self::Absent | Self::Unresolved => &[],
        }
    }

    pub(super) fn targets(&self) -> &[&FallbackTarget] {
        match self {
            Self::Resolved(found) => &found.targets,
            Self::Absent | Self::Unresolved => &[],
        }
    }
}

// _get_fallback_model_group_for_lookup_groups plus has_unattempted_fallback_target over one chain
pub(super) fn resolve<'chain>(
    entries: Option<&'chain [FallbackChainEntry]>,
    lookup_groups: &[&str],
    names: &ProviderNames<'_>,
    attempted: &AttemptedTargets,
) -> ChainState<'chain> {
    let Some(chain) = entries else {
        return ChainState::Absent;
    };
    let Some(found) = resolve_chain(chain, lookup_groups, names, attempted) else {
        return ChainState::Unresolved;
    };
    let decided = found
        .targets
        .iter()
        .map(|target| PolicyTarget {
            model: target_model_group(target).to_owned(),
            target_order: None,
            excluded_deployment_ids: Vec::new(),
        })
        .collect();
    ChainState::Resolved(Found {
        targets: found.targets,
        decided,
        has_unattempted: found.has_unattempted,
    })
}
