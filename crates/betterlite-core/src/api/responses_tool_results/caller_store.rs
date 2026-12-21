use std::sync::Arc;

use betterlite_config::sections::local_ttl_cache::Settings;
use betterlite_context::local_ttl_cache::credential::CredentialIdentity;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_redact::error::RedactionError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCallIdentity<'caller> {
    pub tenant: Option<&'caller str>,
    pub user_id: Option<&'caller str>,
    pub team_id: Option<&'caller str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolCallCaller<'caller> {
    Unauthenticated,
    Authenticated(ToolCallIdentity<'caller>),
}

pub struct ToolCallStore {
    root: DualLocalCache,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl ToolCallStore {
    pub fn new(clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Result<Self, RedactionError> {
        Ok(Self {
            root: DualLocalCache::with_clock(Arc::clone(&clock))?,
            clock,
        })
    }

    #[must_use]
    pub fn for_caller(&self, caller: &ToolCallCaller<'_>) -> Arc<DualLocalCache> {
        match caller {
            ToolCallCaller::Unauthenticated => Arc::new(self.root.scoped(CredentialIdentity {
                authority: String::from("open"),
                principal: String::new(),
            })),
            ToolCallCaller::Authenticated(identity) => {
                if let Some(tenant) = identity.tenant
                    && !tenant.is_empty()
                {
                    return Arc::new(self.root.scoped(CredentialIdentity {
                        authority: String::from("key"),
                        principal: tenant.to_owned(),
                    }));
                }
                if let Some(user_id) = identity.user_id
                    && !user_id.is_empty()
                {
                    return Arc::new(self.root.scoped(CredentialIdentity {
                        authority: String::from("user"),
                        principal: user_id.to_owned(),
                    }));
                }
                if let Some(team_id) = identity.team_id
                    && !team_id.is_empty()
                {
                    return Arc::new(self.root.scoped(CredentialIdentity {
                        authority: String::from("team"),
                        principal: team_id.to_owned(),
                    }));
                }
                Arc::new(DualLocalCache::new(
                    None,
                    None,
                    &Settings::default(),
                    Arc::clone(&self.clock),
                    self.root.diagnostics.clone(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests;
