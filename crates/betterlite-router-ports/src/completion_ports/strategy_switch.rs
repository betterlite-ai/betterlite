use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_router::router_runtime_settings::applied::AppliedStrategy;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_dispatch::error::StrategyDispatchError;
use betterlite_router::strategy_dispatch::groups::RoutingGroups;
use betterlite_router::strategy_dispatch::selector::SelectorState;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;
use betterlite_sdk::router_completion::types::RouterError;

use super::routing::RoutingConfig;
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;

mod tests;

pub trait SelectorChanges: Send + Sync {
    fn changed(&self, state: &SelectorState);
}

#[derive(Default)]
pub struct StrategySwitch {
    current: Mutex<Option<Active>>,
    changes: Option<Arc<dyn SelectorChanges>>,
}

impl<Listener> From<Arc<Listener>> for StrategySwitch
where
    Listener: SelectorChanges + 'static,
{
    fn from(listener: Arc<Listener>) -> Self {
        Self {
            current: Mutex::default(),
            changes: Some(listener),
        }
    }
}

#[derive(Clone)]
pub(super) struct Active {
    owner: Weak<ProxyRouter>,
    applied: Option<AppliedStrategy>,
    pub(super) strategy: RoutingStrategy,
    pub(super) dispatch: StrategyDispatch,
    pub(super) groups: Arc<RoutingGroups>,
    pub(super) indexes: Arc<RouterIndexes>,
}

impl RoutingConfig {
    // Take both inputs under the switch lock so concurrent selections cannot replay an older update.
    pub(super) fn active(&self, router: &Arc<ProxyRouter>) -> Result<Active, RouterError> {
        let slot = &self.switch.current;
        let mut current = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let indexes = router.indexes_snapshot();
        let owner = Arc::downgrade(router);
        let applied = router.applied_settings().strategy;
        let previous = current
            .as_mut()
            .filter(|old| old.applied.is_some() || old.strategy == self.strategy);
        let mut rebuild = true;
        let mut next = if let Some(last) = previous {
            // A replacement may be visible before the sync republishes its stored settings.
            rebuild = last.groups_changed(&owner, &indexes);
            if !rebuild && applied.or(last.applied) == last.applied {
                last.owner = owner;
                last.indexes = indexes;
                return Ok(last.clone());
            }
            last.clone()
        } else {
            Active {
                owner: Weak::new(),
                applied: None,
                strategy: self.strategy,
                dispatch: StrategyDispatch::new(self.strategy, None)
                    .map_err(|error| RouterError::from(error.to_string()))?,
                groups: Arc::default(),
                indexes: Arc::clone(&indexes),
            }
        };
        next.refresh(applied, indexes, rebuild)?;
        next.owner = owner;
        if let Some(changes) = &self.switch.changes {
            changes.changed(&next.dispatch.state());
        }
        *current = Some(next.clone());
        Ok(next)
    }
}

impl Active {
    fn groups_changed(&self, owner: &Weak<ProxyRouter>, indexes: &Arc<RouterIndexes>) -> bool {
        if Arc::ptr_eq(&self.indexes, indexes) {
            return false;
        }
        self.owner.ptr_eq(owner) || self.indexes.routing_groups != indexes.routing_groups
    }

    fn refresh(
        &mut self,
        applied: Option<AppliedStrategy>,
        indexes: Arc<RouterIndexes>,
        mut rebuild: bool,
    ) -> Result<(), RouterError> {
        let dispatch_error = |error: StrategyDispatchError| RouterError::from(error.to_string());
        self.dispatch.recycle_retired();
        if let Some(update) = applied
            && self.applied != Some(update)
        {
            let changed = self.strategy != update.strategy;
            rebuild |= changed;
            self.apply(update, changed).map_err(dispatch_error)?;
            self.strategy = update.strategy;
            self.applied = Some(update);
        }
        if rebuild {
            self.dispatch
                .unregister(&self.groups.selector_ids)
                .map_err(dispatch_error)?;
            let groups = build_groups(&indexes.routing_groups, &mut self.dispatch)?;
            for selector in &groups.selector_ids {
                self.dispatch
                    .register_selector(*selector)
                    .map_err(dispatch_error)?;
            }
            self.groups = Arc::new(groups);
        }
        self.indexes = indexes;
        Ok(())
    }

    fn apply(
        &mut self,
        update: AppliedStrategy,
        changed: bool,
    ) -> Result<(), StrategyDispatchError> {
        if update.strategy == RoutingStrategy::Lar1 {
            return self.dispatch.apply_lar1(update.thresholds);
        }
        if changed {
            self.dispatch.init(update.strategy, Some(update.args))?;
            return Ok(());
        }
        if let ArgsUpdate::KeptPrevious { error } =
            self.dispatch.apply_updated_args(Some(update.args))
        {
            tracing::warn!(%error, "Invalid routing_strategy_args {:?} for '{}'; keeping the previous ones", update.args, update.strategy.wire_name());
        }
        Ok(())
    }
}

pub(super) fn build_groups(
    index: &RoutingGroupIndex,
    dispatch: &mut StrategyDispatch,
) -> Result<RoutingGroups, RouterError> {
    let mut args = BTreeMap::new();
    for (name, strategy, fields) in index.strategy_arguments() {
        let value = serde_json::to_value(fields)?;
        let applied = AppliedStrategy::decode(strategy, &value)
            .map_err(|error| RouterError::from(error.to_string()))?;
        args.insert(name, applied.args);
    }
    index
        .dispatch_groups(dispatch, &|group| {
            args.get(group.group_name.as_str()).copied()
        })
        .map_err(|error| RouterError::from(error.to_string()))
}
