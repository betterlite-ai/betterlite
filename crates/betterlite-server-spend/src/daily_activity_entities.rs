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
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::customer_read::error::StoreError;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::tag_reads::error::TagReadError;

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

// Everything a resolver reads, bundled from the request: the caller key, the writer pool and the user lookup.
pub struct EntityScopeContext<'caller> {
    pub auth: &'caller UserAPIKeyAuth,
    pub lookup: &'caller UserLookup,
    pub database: Option<Arc<PostgresStore>>,
}

impl EntityScopeContext<'_> {
    // the owner functions report NoDbConnected themselves, so a booted-without-a-database proxy still answers
    #[must_use]
    pub fn store(&self) -> Arc<PostgresStore> {
        match &self.database {
            Some(store) => Arc::clone(store),
            None => Arc::new(PostgresStore { pool: None }),
        }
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
    #[error("{entity} analytics is not built yet")]
    NotBuilt { entity: &'static str },
}

// every ScopeDenied lands in Denied, so a route matches one variant for both user and customer denials
impl From<ScopesError> for EntityScopeError {
    fn from(error: ScopesError) -> Self {
        match error {
            ScopesError::Denied(denied) => Self::Denied(denied),
            ScopesError::Caller(error) => Self::Scopes(ScopesError::Caller(error)),
            ScopesError::Team(error) => Self::Scopes(ScopesError::Team(error)),
            ScopesError::Scope(error) => Self::Scopes(ScopesError::Scope(error)),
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
        EntityQueryParams::User(params) => user_entity_query(params),
        EntityQueryParams::Team(params) => team_entity_query(params),
        EntityQueryParams::Tag(params) => tag_entity_query(params),
        EntityQueryParams::Organization(params) => organization_entity_query(params),
        EntityQueryParams::Customer(params) => customer_entity_query(params),
        EntityQueryParams::Agent(params) => agent_entity_query(params),
    }
}

pub async fn resolve_entity_scope(
    entity: Entity,
    context: &EntityScopeContext<'_>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError> {
    match entity {
        Entity::User => resolve_user(context.auth, query).map_err(EntityScopeError::from),
        Entity::Team => team_scope(context, query).await,
        Entity::Tag => resolve_tag(context, query).await,
        Entity::Organization => resolve_organization(context, query).await,
        Entity::Customer => resolve_customer(context, query).await,
        Entity::Agent => Err(EntityScopeError::NotBuilt { entity: "agent" }),
    }
}

// _resolve_team's collaborators: the team scope reads the user lookup and the booted client
async fn team_scope(
    context: &EntityScopeContext<'_>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError> {
    let database = context.store();
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.as_ref(),
        reader: database.as_ref(),
        availability: &availability,
    };
    resolve_team(context.auth, query, context.lookup, Some(client))
        .await
        .map_err(EntityScopeError::from)
}
