use betterlite_analytics::canonical_date::{PublicError, PublicFailure, raise_public};
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;

use crate::daily_activity_entities::EntityScopeError;

#[derive(Debug, thiserror::Error)]
pub enum DailyActivityScopeError {
    #[error(transparent)]
    Database(#[from] ProxyCheckError),
    #[error("{}", .0.detail.error)]
    Public(PublicError),
    #[error("{0}")]
    Resolver(#[source] EntityScopeError),
}

// _resolved_scope raises only the ScopeDenied the resolvers hand back, and every other failure reaches the route as it is
impl From<EntityScopeError> for DailyActivityScopeError {
    fn from(error: EntityScopeError) -> Self {
        match error {
            EntityScopeError::Denied(denied) => {
                Self::Public(raise_public(PublicFailure::ScopeDenied(denied)))
            }
            EntityScopeError::Scopes(scopes) => Self::Resolver(EntityScopeError::Scopes(scopes)),
            EntityScopeError::Tag(tag) => Self::Resolver(EntityScopeError::Tag(tag)),
            EntityScopeError::Organization(organization) => {
                Self::Resolver(EntityScopeError::Organization(organization))
            }
            EntityScopeError::Customer(customer) => {
                Self::Resolver(EntityScopeError::Customer(customer))
            }
            EntityScopeError::NotBuilt { entity } => {
                Self::Resolver(EntityScopeError::NotBuilt { entity })
            }
        }
    }
}
