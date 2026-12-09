#![cfg(test)]

mod support;

use betterlite_analytics::canonical_date::ScopeDenial;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_models::decisions::Json;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::tag_reads::error::TagReadError;
use rstest::rstest;

use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_entities::customer::resolve_customer;
use crate::daily_activity_entities::organization::resolve_organization;
use crate::daily_activity_entities::query::{
    AgentQueryParams, CustomerQueryParams, EntityQueryParams, OrganizationQueryParams,
    TagQueryParams, agent_entity_query, customer_entity_query, organization_entity_query,
    tag_entity_query,
};
use crate::daily_activity_entities::resolvers::{
    AGENT_RESOLVER, CUSTOMER_RESOLVER, ORGANIZATION_RESOLVER, TAG_RESOLVER,
};
use crate::daily_activity_entities::tag::resolve_tag;
use crate::daily_activity_entities::testing::user_lookup;
use crate::daily_activity_entities::{
    EntityScopeError, entity_resolver, parse_entity_query, resolve_entity_scope,
};
use crate::daily_activity_scopes::query::{
    TeamQueryParams, UserQueryParams, team_entity_query, user_entity_query,
};
use crate::daily_activity_scopes::resolvers::{Entity, TEAM_RESOLVER, USER_RESOLVER};

use support::{
    CUSTOMER_SEED, Database, EMPTY_QUERY, ORGANIZATION_SEED, TAG_SEED, TEAM_SEED, auth, context,
};

include!("tests/query.rs");
include!("tests/dispatch.rs");
include!("tests/tag.rs");
include!("tests/organization.rs");
include!("tests/customer.rs");
include!("tests/agent.rs");
include!("tests/resolvers.rs");
include!("tests/testing.rs");
