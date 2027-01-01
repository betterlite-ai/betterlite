use std::mem::take;
use std::sync::PoisonError;

use betterlite_router::router_core::services::KeptDispatch;
use betterlite_router::router_runtime_settings::applied::AppliedStrategy;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_dispatch::args::SelectorArgs;
use betterlite_router::strategy_dispatch::error::StrategyDispatchError;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;
use betterlite_sdk::router_completion::types::RouterError;

use super::routing::RoutingConfig;
use crate::proxy_router::router::ProxyRouter;

mod tests;

// The strategy and arguments one selection routes with, read once so its route shape and its dispatch agree
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Settled {
    pub(crate) strategy: RoutingStrategy,
    pub(crate) args: Option<SelectorArgs>,
}

impl From<AppliedStrategy> for Settled {
    fn from(update: AppliedStrategy) -> Self {
        Self {
            strategy: update.strategy,
            args: update.args,
        }
    }
}

// Publish the services before another selection can see the new strategy.
pub(crate) fn settle(config: &RoutingConfig, router: &ProxyRouter) -> Result<Settled, RouterError> {
    let Some(switch) = config.services.strategy_switch() else {
        // a router that keeps no dispatch builds one per call from the applied value, else from startup's
        let boot = Settled {
            strategy: config.strategy,
            args: None,
        };
        return Ok(router
            .applied_settings()
            .strategy
            .map_or(boot, Settled::from));
    };
    let failed = |error: StrategyDispatchError| RouterError::from(error.to_string());
    let mut held = switch.kept.lock().unwrap_or_else(PoisonError::into_inner);
    let applied = router.applied_settings().strategy;
    let indexes = router.indexes_snapshot();
    let mut kept = match held.take() {
        Some(stored) => stored,
        None => KeptDispatch {
            strategy: config.strategy,
            applied: None,
            groups: RoutingGroupIndex::default(),
            group_selectors: Vec::new(),
            dispatch: StrategyDispatch::new(config.strategy, None).map_err(failed)?,
        },
    };
    let changed = apply(&mut kept, applied, &indexes.routing_groups);
    let state = kept.dispatch.state();
    let strategy = kept.strategy;
    *held = Some(kept);
    if changed.map_err(failed)? {
        switch.changes.changed(&state);
    }
    drop(held);
    Ok(Settled {
        strategy,
        args: state.selector.map(|selector| selector.args),
    })
}

// a new strategy re-inits and rebuilds the groups, new arguments alone rebuild the default selector, new groups only theirs
fn apply(
    kept: &mut KeptDispatch,
    applied: Option<AppliedStrategy>,
    groups: &RoutingGroupIndex,
) -> Result<bool, StrategyDispatchError> {
    let mut changed = false;
    let mut rebuild_groups = kept.groups != *groups;
    if let Some(update) = applied
        && kept.applied != applied
    {
        let previous = kept.applied.replace(update);
        changed = if update.strategy != kept.strategy {
            let initialized = init(kept, update);
            rebuild_groups |= initialized;
            initialized
        } else if previous.and_then(|before| before.args) != update.args {
            rebuilt_args(&mut kept.dispatch, update)
        } else {
            false
        };
    }
    if rebuild_groups {
        let retired = take(&mut kept.group_selectors);
        kept.dispatch.unregister(&retired)?;
        kept.group_selectors = groups.register_group_selectors(&mut kept.dispatch)?;
        kept.groups = groups.clone();
        changed = true;
    }
    Ok(changed)
}

// routing_strategy_init, while apply_lar1_routing_strategy sets its custom strategy and leaves the selectors registered
fn init(kept: &mut KeptDispatch, update: AppliedStrategy) -> bool {
    if update.strategy == RoutingStrategy::Lar1 {
        kept.strategy = update.strategy;
        return true;
    }
    match kept.dispatch.init(update.strategy, update.args) {
        Ok(_state) => {
            kept.strategy = update.strategy;
            true
        }
        Err(error) => {
            // routing_strategy_init raises before the strategy is set, so the router keeps routing as before
            tracing::error!(%error, strategy = update.strategy.wire_name(), "the routing strategy could not be applied; keeping the previous one");
            false
        }
    }
}

// _apply_updated_routing_strategy_args: a selector whose new arguments fail to validate stays as it was
fn rebuilt_args(dispatch: &mut StrategyDispatch, update: AppliedStrategy) -> bool {
    match dispatch.apply_updated_args(update.args) {
        ArgsUpdate::Rebuilt { .. } => true,
        ArgsUpdate::KeptPrevious { error } => {
            tracing::error!(
                %error,
                "Invalid routing_strategy_args {:?} for '{}'; keeping the previous ones",
                update.args,
                update.strategy.wire_name()
            );
            false
        }
        ArgsUpdate::NoSelector | ArgsUpdate::Lar1Delegated => false,
    }
}
