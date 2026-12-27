pub mod agent;
pub mod customer;
pub mod metadata;
pub mod organization;
pub mod query;
pub mod resolvers;
pub mod tag;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

mod tests;

use std::sync::Arc;

use betterlite_analytics::canonical_date::ScopeDenied;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::customer_read::error::StoreError;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::tag_reads::error::TagReadError;

use self::agent::{AgentScopes, resolve_agent};
use self::customer::resolve_customer;
use self::organization::resolve_organization;
use self::query::{
    EntityQueryParams, agent_entity_query, customer_entity_query, organization_entity_query,
    tag_entity_query,
};
use self::resolvers::{AGENT_RESOLVER, CUSTOMER_RESOLVER, ORGANIZATION_RESOLVER, TAG_RESOLVER};
use self::tag::resolve_tag;
use crate::daily_activity_scopes::build::{ResolvedScope, ScopesError};
use crate::daily_activity_scopes::query::{EntityQuery, team_entity_query, user_entity_query};
use crate::daily_activity_scopes::resolvers::{
    Entity, EntityScopeResolver, TEAM_RESOLVER, USER_RESOLVER,
};
use crate::daily_activity_scopes::team::resolve_team;
use crate::daily_activity_scopes::user::resolve_user;
use betterlite_server_mcp::agent_daily_activity::error::AgentActivityError;

// Everything a resolver reads, bundled from the request: the caller key, prisma_client.db and the user lookup.
pub struct EntityScopeContext<'caller, Agents> {
    pub agents: &'caller Agents,
    pub auth: &'caller UserAPIKeyAuth,
    pub lookup: &'caller UserLookup,
    pub database: Option<RoutedStores>,
}

impl<Agents> EntityScopeContext<'_, Agents> {
    // the owner functions report NoDbConnected themselves, so a booted-without-a-database proxy still answers
    #[must_use]
    pub fn store(&self) -> Arc<PostgresStore> {
        self.database.as_ref().map_or_else(
            || Arc::new(PostgresStore { pool: None }),
            |stores| Arc::clone(&stores.writer),
        )
    }

    // a proxy booted without a database has no shared flags to join, so its pool-less writer answers every read
    #[must_use]
    pub fn stores(&self) -> RoutedStores {
        self.database
            .clone()
            .unwrap_or_else(|| RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EntityScopeError {
    #[error("{}", .0.reason)]
    Denied(ScopeDenied),
    #[error(transparent)]
    Scopes(ScopesError),
    #[error(transparent)]
    Tag(#[from] TagReadError),
    #[error(transparent)]
    Organization(#[from] OrganizationActivityError),
    #[error(transparent)]
    Customer(#[from] StoreError),
    #[error(transparent)]
    Agent(#[from] AgentActivityError),
}

// every ScopeDenied lands in Denied, so a route matches one variant for both user and customer denials
impl From<ScopesError> for EntityScopeError {
    fn from(error: ScopesError) -> Self {
        match error {
            ScopesError::Denied(denied) => Self::Denied(denied),
            ScopesError::Caller(caller) => Self::Scopes(ScopesError::Caller(caller)),
            ScopesError::Team(team) => Self::Scopes(ScopesError::Team(team)),
            ScopesError::Scope(scope) => Self::Scopes(ScopesError::Scope(scope)),
        }
    }
}

#[must_use]
pub const fn entity_resolver(entity: Entity) -> &'static EntityScopeResolver {
    match entity {
        Entity::User => &USER_RESOLVER,
        Entity::Team => &TEAM_RESOLVER,
        Entity::Tag => &TAG_RESOLVER,
        Entity::Organization => &ORGANIZATION_RESOLVER,
        Entity::Customer => &CUSTOMER_RESOLVER,
        Entity::Agent => &AGENT_RESOLVER,
    }
}

#[must_use]
pub fn parse_entity_query(params: EntityQueryParams) -> EntityQuery {
    match params {
        EntityQueryParams::User(query) => user_entity_query(query),
        EntityQueryParams::Team(query) => team_entity_query(query),
        EntityQueryParams::Tag(query) => tag_entity_query(&query),
        EntityQueryParams::Organization(query) => organization_entity_query(&query),
        EntityQueryParams::Customer(query) => customer_entity_query(&query),
        EntityQueryParams::Agent(query) => agent_entity_query(&query),
    }
}

pub async fn resolve_entity_scope<Agents: AgentScopes>(
    entity: Entity,
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError> {
    match entity {
        Entity::User => resolve_user(context.auth, query).map_err(EntityScopeError::from),
        // _resolve_team's collaborators: the user lookup and prisma_client.db
        Entity::Team => {
            let stores = context.stores();
            resolve_team(context.auth, query, context.lookup, Some(stores.client()))
                .await
                .map_err(EntityScopeError::from)
        }
        Entity::Tag => resolve_tag(context, query).await,
        Entity::Organization => resolve_organization(context, query).await,
        Entity::Customer => resolve_customer(context, query).await,
        Entity::Agent => resolve_agent(context, query).await,
    }
}
