use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_server_management::team_activity::scope::ApiKeyFilter;
use indexmap::IndexMap;

use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_scopes::build::{ResolvedScope, ScopeSelection, build_scope};
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

// {entity_id: {field: alias}} for the owner rows, an absent alias kept as null
pub(super) fn alias_metadata(
    rows: BTreeMap<String, Option<String>>,
    field: &str,
) -> EntityMetadata {
    let mut metadata = EntityMetadata::new();
    for (entity_id, alias) in rows {
        let mut fields = IndexMap::new();
        fields.insert(field.to_owned(), alias.map_or(Json::Null, Json::Text));
        metadata.insert(entity_id, fields);
    }
    metadata
}

// the organization and customer halves end in the same build_scope: owner ids, aliases and the query's key
pub(super) fn metadata_scope(
    resolver: &EntityScopeResolver,
    query: &EntityQuery,
    entity_ids: Option<Vec<String>>,
    entity_metadata: EntityMetadata,
) -> Result<ResolvedScope, EntityScopeError> {
    let selection = ScopeSelection {
        entity_ids,
        exclude_entity_ids: query.exclude_entity_ids.clone(),
        api_key_filter: query.api_key_hash.clone().map(ApiKeyFilter::One),
        entity_metadata: Some(entity_metadata),
    };
    Ok(build_scope(resolver, query, selection)?)
}
