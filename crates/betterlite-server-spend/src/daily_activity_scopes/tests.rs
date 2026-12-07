#![cfg(test)]

mod support;

use betterlite_analytics::canonical_date::{ScopeDenial, ScopeDenied};
use betterlite_db::daily_activity_contracts::DailyActivityScopeInput;
use betterlite_db::daily_activity_contracts::identifiers::{
    DailyActivityError, DailyActivityTable,
};
use betterlite_models::decisions::Json;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use betterlite_server_management::team_activity::scope::ApiKeyFilter;
use indexmap::IndexMap;

use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_scopes::build::{ScopeSelection, ScopesError, build_scope};
use crate::daily_activity_scopes::query::{
    TeamQueryParams, USER_API_KEY_DESCRIPTION, USER_CURRENT_DAY_DESCRIPTION,
    USER_END_DATE_DESCRIPTION, USER_MODEL_DESCRIPTION, USER_START_DATE_DESCRIPTION,
    USER_TIMEZONE_DESCRIPTION, USER_USER_ID_DESCRIPTION, UserQueryParams, split_excluded_ids,
    split_ids, team_entity_query, user_entity_query,
};
use crate::daily_activity_scopes::resolvers::{Entity, TEAM_RESOLVER, USER_RESOLVER};
use crate::daily_activity_scopes::team::resolve_team;
use crate::daily_activity_scopes::user::resolve_user;

use support::{
    auth, database, entity_query, lookup, team_params, team_row, team_row_without_alias,
    user_params,
};

#[test]
fn query_split_ids_keeps_empty_segments() {
    assert_eq!(
        split_ids(Some("a,,b")),
        Some(vec![String::from("a"), String::new(), String::from("b")])
    );
    assert_eq!(
        split_ids(Some(" a , a ")),
        Some(vec![String::from(" a "), String::from(" a ")])
    );
    assert_eq!(
        split_ids(Some("a,a")),
        Some(vec![String::from("a"), String::from("a")])
    );
}

#[test]
fn query_split_ids_absent_and_empty_are_none() {
    assert_eq!(split_ids(None), None);
    assert_eq!(split_ids(Some("")), None);
}

#[test]
fn query_split_excluded_ids_returns_empty_for_absent() {
    assert_eq!(split_excluded_ids(None), Vec::<String>::new());
    assert_eq!(split_excluded_ids(Some("")), Vec::<String>::new());
    assert_eq!(
        split_excluded_ids(Some("x,,y")),
        vec![String::from("x"), String::new(), String::from("y")]
    );
}

#[test]
fn query_user_entity_query_copies_every_field() {
    let mut params = user_params();
    params.start_date = Some(String::from("2024-01-01"));
    params.end_date = Some(String::from("2024-01-31"));
    params.model = Some(String::from("gpt-4o"));
    params.api_key_hash = Some(String::from("sk-1"));
    params.user_id = Some(String::from("alice"));
    params.timezone = Some(480);
    params.include_current_utc_day = true;
    let mut expected = entity_query();
    expected.start_date = Some(String::from("2024-01-01"));
    expected.end_date = Some(String::from("2024-01-31"));
    expected.model = Some(String::from("gpt-4o"));
    expected.api_key_hash = Some(String::from("sk-1"));
    expected.entity_ids = Some(vec![String::from("alice")]);
    expected.timezone_offset_minutes = Some(480);
    expected.include_current_utc_day = true;
    assert_eq!(user_entity_query(params), expected);
}

#[test]
fn query_user_entity_query_keeps_empty_user_id() {
    let mut params = user_params();
    params.user_id = Some(String::new());
    let query = user_entity_query(params);
    assert_eq!(query.entity_ids, Some(vec![String::new()]));
    assert!(query.exclude_entity_ids.is_empty());
}

#[test]
fn query_team_entity_query_splits_and_disables_current_day() {
    let mut params = team_params();
    params.team_ids = Some(String::from("a,,b"));
    params.exclude_team_ids = Some(String::from("x,y"));
    params.start_date = Some(String::from("2024-02-01"));
    params.model = Some(String::from("gpt-4o-mini"));
    params.timezone = Some(-300);
    let query = team_entity_query(params);
    assert_eq!(
        query.entity_ids,
        Some(vec![String::from("a"), String::new(), String::from("b")])
    );
    assert_eq!(
        query.exclude_entity_ids,
        vec![String::from("x"), String::from("y")]
    );
    assert_eq!(query.start_date.as_deref(), Some("2024-02-01"));
    assert_eq!(query.model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(query.timezone_offset_minutes, Some(-300));
    assert!(!query.include_current_utc_day);
}

#[test]
fn query_team_entity_query_absent_lists() {
    let query = team_entity_query(team_params());
    assert_eq!(query.entity_ids, None);
    assert!(query.exclude_entity_ids.is_empty());
    assert!(!query.include_current_utc_day);
}

#[test]
fn query_params_deserialize_with_defaults() {
    let user: UserQueryParams = serde_json::from_str("{}").unwrap();
    assert_eq!(user, user_params());
    let team: TeamQueryParams = serde_json::from_str("{}").unwrap();
    assert_eq!(team, team_params());
}

#[test]
fn query_params_read_api_key_wire_name() {
    let user: UserQueryParams = serde_json::from_str(r#"{"api_key":"sk-1"}"#).unwrap();
    assert_eq!(user.api_key_hash, Some(String::from("sk-1")));
    let team: TeamQueryParams = serde_json::from_str(r#"{"api_key":"sk-2"}"#).unwrap();
    assert_eq!(team.api_key_hash, Some(String::from("sk-2")));
}

#[test]
fn query_descriptions_match_litellm() {
    assert_eq!(
        USER_START_DATE_DESCRIPTION,
        "Start date in YYYY-MM-DD format"
    );
    assert_eq!(USER_END_DATE_DESCRIPTION, "End date in YYYY-MM-DD format");
    assert_eq!(USER_MODEL_DESCRIPTION, "Filter by specific model");
    assert_eq!(USER_API_KEY_DESCRIPTION, "Filter by specific API key");
    assert_eq!(
        USER_USER_ID_DESCRIPTION,
        "Filter by specific user ID. Admins can filter by any user or omit for global view. Non-admins must provide their own user_id."
    );
    assert_eq!(
        USER_TIMEZONE_DESCRIPTION,
        "Timezone offset in minutes from UTC (e.g., 480 for PST). Matches JavaScript's Date.getTimezoneOffset() convention."
    );
    assert_eq!(
        USER_CURRENT_DAY_DESCRIPTION,
        "When the range ends on the caller's current local day, extend it to today's UTC bucket so spend written after the caller's local midnight (in UTC terms) is included. Requires the timezone parameter. Historical ranges are never extended."
    );
}

const fn selection(api_key_filter: Option<ApiKeyFilter>) -> ScopeSelection {
    ScopeSelection {
        entity_ids: None,
        exclude_entity_ids: Vec::new(),
        api_key_filter,
        entity_metadata: None,
    }
}

#[test]
fn build_scope_without_api_key_filter_has_no_keys() {
    let mut query = entity_query();
    query.start_date = Some(String::from("2024-01-01"));
    let resolved = build_scope(&USER_RESOLVER, &query, selection(None)).unwrap();
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.api_keys, None);
    assert_eq!(input.start_date, "2024-01-01");
    assert_eq!(input.end_date, "");
    assert_eq!(input.table, DailyActivityTable::User);
    assert_eq!(input.entity_id_field, "user_id");
    assert_eq!(input.entity_ids, None);
    assert!(resolved.entity_metadata.is_none());
}

#[test]
fn build_scope_empty_api_key_string_has_no_keys() {
    let filter = Some(ApiKeyFilter::One(String::new()));
    let resolved = build_scope(&USER_RESOLVER, &entity_query(), selection(filter)).unwrap();
    assert_eq!(resolved.scope.as_ref().api_keys, None);
}

#[test]
fn build_scope_single_key_becomes_one_entry() {
    let mut chosen = selection(Some(ApiKeyFilter::One(String::from("sk-1"))));
    chosen.entity_ids = Some(vec![String::from("alice")]);
    chosen.exclude_entity_ids = vec![String::from("bob")];
    let resolved = build_scope(&USER_RESOLVER, &entity_query(), chosen).unwrap();
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.api_keys, Some(vec![String::from("sk-1")]));
    assert_eq!(input.entity_ids, Some(vec![String::from("alice")]));
    assert_eq!(input.exclude_entity_ids, vec![String::from("bob")]);
}

#[test]
fn build_scope_empty_key_list_stays_restrictive() {
    let mut chosen = selection(Some(ApiKeyFilter::Many(Vec::new())));
    chosen.entity_ids = Some(Vec::new());
    let resolved = build_scope(&USER_RESOLVER, &entity_query(), chosen).unwrap();
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.api_keys, Some(Vec::new()));
    assert_eq!(input.entity_ids, Some(Vec::new()));
}

#[test]
fn build_scope_key_list_is_used_as_given() {
    let filter = Some(ApiKeyFilter::Many(vec![
        String::from("sk-a"),
        String::from("sk-b"),
    ]));
    let resolved = build_scope(&USER_RESOLVER, &entity_query(), selection(filter)).unwrap();
    assert_eq!(
        resolved.scope.as_ref().api_keys,
        Some(vec![String::from("sk-a"), String::from("sk-b")])
    );
}

#[test]
fn build_scope_copies_query_fields_and_metadata() {
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("ignored")]);
    query.api_key_hash = Some(String::from("ignored"));
    query.start_date = Some(String::from("2024-03-01"));
    query.end_date = Some(String::from("2024-03-31"));
    query.model = Some(String::from("gpt-4o"));
    query.timezone_offset_minutes = Some(60);
    query.include_current_utc_day = true;
    let mut alias = IndexMap::new();
    alias.insert(
        String::from("team_alias"),
        Json::Text(String::from("Alpha")),
    );
    let mut metadata = EntityMetadata::new();
    metadata.insert(String::from("team-a"), alias);
    let mut chosen = selection(None);
    chosen.entity_metadata = Some(metadata.clone());
    let resolved = build_scope(&TEAM_RESOLVER, &query, chosen).unwrap();
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.table, DailyActivityTable::Team);
    assert_eq!(input.start_date, "2024-03-01");
    assert_eq!(input.end_date, "2024-03-31");
    assert_eq!(input.model.as_deref(), Some("gpt-4o"));
    assert_eq!(input.timezone_offset_minutes, Some(60));
    assert!(input.include_current_utc_day);
    assert_eq!(input.entity_ids, None);
    assert_eq!(input.api_keys, None);
    assert_eq!(resolved.entity_metadata, Some(metadata));
}

#[test]
fn build_scope_wrong_entity_field_reports_scope_error() {
    let mut resolver = USER_RESOLVER;
    resolver.entity_id_field = "team_id";
    let error = build_scope(&resolver, &entity_query(), selection(None)).unwrap_err();
    let ScopesError::Scope(DailyActivityError::EntityField { field, table }) = error else {
        panic!("expected the entity field check");
    };
    assert_eq!(field, "team_id");
    assert_eq!(table, "litellm_dailyuserspend");
}

#[test]
fn user_resolve_admin_requested_id_builds_scope() {
    let caller = auth(r#"{"user_id":"root","user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("target"), String::from("later")]);
    let resolved = resolve_user(&caller, &query).unwrap();
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.entity_ids, Some(vec![String::from("target")]));
    assert_eq!(input.table, DailyActivityTable::User);
    assert_eq!(input.entity_id_field, "user_id");
    assert!(resolved.entity_metadata.is_none());
}

#[test]
fn user_resolve_admin_without_id_is_global() {
    let caller = auth(r#"{"user_id":"root","user_role":"proxy_admin"}"#);
    let resolved = resolve_user(&caller, &entity_query()).unwrap();
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.entity_ids, None);
    assert_eq!(input.api_keys, None);
    assert_eq!(input.exclude_entity_ids, Vec::<String>::new());
}

#[test]
fn user_resolve_non_admin_gets_own_id() {
    let caller = auth(r#"{"user_id":"alice","user_role":"internal_user"}"#);
    let resolved = resolve_user(&caller, &entity_query()).unwrap();
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("alice")])
    );
}

#[test]
fn user_resolve_non_admin_other_user_is_denied() {
    let caller = auth(r#"{"user_id":"alice","user_role":"internal_user"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("bob")]);
    let error = resolve_user(&caller, &query).unwrap_err();
    let ScopesError::Denied(denied) = error else {
        panic!("expected a denial");
    };
    let expected = ScopeDenied {
        status: ScopeDenial::Forbidden,
        reason: String::from("Non-admin users can only view their own spend data."),
    };
    assert_eq!(denied, expected);
}

#[test]
fn user_resolve_empty_user_id_is_a_requested_user() {
    let caller = auth(r#"{"user_id":"alice","user_role":"internal_user"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::new()]);
    let error = resolve_user(&caller, &query).unwrap_err();
    let ScopesError::Denied(denied) = error else {
        panic!("expected a denial");
    };
    assert_eq!(
        denied.reason,
        "Non-admin users can only view their own spend data."
    );
}

#[test]
fn user_resolve_empty_id_list_is_treated_as_absent() {
    let caller = auth(r#"{"user_id":"root","user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(Vec::new());
    let resolved = resolve_user(&caller, &query).unwrap();
    assert_eq!(resolved.scope.as_ref().entity_ids, None);
}

#[test]
fn user_resolve_service_account_is_raised() {
    let caller = auth(r#"{"user_id":null,"user_role":"internal_user"}"#);
    let error = resolve_user(&caller, &entity_query()).unwrap_err();
    let ScopesError::Caller(raised) = error else {
        panic!("expected the service-account guard");
    };
    assert_eq!(raised, ManagementGuardError::ServiceAccountAnalytics);
    assert_eq!(
        raised.status_code().map(|status| status.as_u16()),
        Some(403)
    );
}

#[test]
fn user_resolve_api_key_filter_is_single() {
    let caller = auth(r#"{"user_id":"alice","user_role":"internal_user"}"#);
    let mut query = entity_query();
    query.api_key_hash = Some(String::from("sk-1"));
    let resolved = resolve_user(&caller, &query).unwrap();
    assert_eq!(
        resolved.scope.as_ref().api_keys,
        Some(vec![String::from("sk-1")])
    );
    query.api_key_hash = Some(String::new());
    let resolved_empty = resolve_user(&caller, &query).unwrap();
    assert_eq!(resolved_empty.scope.as_ref().api_keys, None);
}

#[tokio::test]
async fn team_resolve_returns_alias_metadata() {
    let seed = format!(
        "{}{}",
        team_row("team-a", "Alpha"),
        team_row_without_alias("team-b")
    );
    let fixture = database(&seed).await;
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("team-a"), String::from("team-b")]);
    query.exclude_entity_ids = vec![String::from("team-x")];
    query.api_key_hash = Some(String::from("sk-1"));
    query.start_date = Some(String::from("2024-01-01"));
    query.timezone_offset_minutes = Some(480);
    query.include_current_utc_day = true;
    let resolved = resolve_team(&caller, &query, &lookup(), Some(fixture.client()))
        .await
        .unwrap();
    fixture.close().await;
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(input.table, DailyActivityTable::Team);
    assert_eq!(input.entity_id_field, "team_id");
    assert_eq!(
        input.entity_ids,
        Some(vec![String::from("team-a"), String::from("team-b")])
    );
    assert_eq!(input.exclude_entity_ids, vec![String::from("team-x")]);
    assert_eq!(input.api_keys, Some(vec![String::from("sk-1")]));
    assert_eq!(input.start_date, "2024-01-01");
    assert_eq!(input.timezone_offset_minutes, Some(480));
    assert!(input.include_current_utc_day);
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["team-a"]["team_alias"],
        Json::Text(String::from("Alpha"))
    );
    assert_eq!(metadata["team-b"]["team_alias"], Json::Null);
}

#[tokio::test]
async fn team_resolve_absent_ids_returns_all_aliases() {
    let seed = format!(
        "{}{}",
        team_row("team-a", "Alpha"),
        team_row("team-b", "Beta")
    );
    let fixture = database(&seed).await;
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let resolved = resolve_team(&caller, &entity_query(), &lookup(), Some(fixture.client()))
        .await
        .unwrap();
    fixture.close().await;
    assert_eq!(resolved.scope.as_ref().entity_ids, None);
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["team-b"]["team_alias"],
        Json::Text(String::from("Beta"))
    );
}

#[tokio::test]
async fn team_resolve_missing_teams_keep_empty_metadata() {
    let fixture = database("").await;
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("ghost")]);
    let resolved = resolve_team(&caller, &query, &lookup(), Some(fixture.client()))
        .await
        .unwrap();
    fixture.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("ghost")])
    );
    assert_eq!(resolved.entity_metadata, Some(EntityMetadata::new()));
}

#[tokio::test]
async fn team_resolve_comma_ids_are_rejoined() {
    let fixture = database("").await;
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("team-a,team-b")]);
    query.exclude_entity_ids = vec![String::from("team-x,team-y")];
    let resolved = resolve_team(&caller, &query, &lookup(), Some(fixture.client()))
        .await
        .unwrap();
    fixture.close().await;
    let input: &DailyActivityScopeInput = resolved.scope.as_ref();
    assert_eq!(
        input.entity_ids,
        Some(vec![String::from("team-a"), String::from("team-b")])
    );
    assert_eq!(
        input.exclude_entity_ids,
        vec![String::from("team-x"), String::from("team-y")]
    );
}

#[tokio::test]
async fn team_resolve_two_excluded_ids_are_rejoined() {
    let fixture = database("").await;
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("team-a")]);
    query.exclude_entity_ids = vec![String::from("team-x"), String::from("team-y")];
    let resolved = resolve_team(&caller, &query, &lookup(), Some(fixture.client()))
        .await
        .unwrap();
    fixture.close().await;
    assert_eq!(
        resolved.scope.as_ref().exclude_entity_ids,
        vec![String::from("team-x"), String::from("team-y")]
    );
}

#[tokio::test]
async fn team_resolve_empty_api_key_leaves_no_filter() {
    let fixture = database("").await;
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.api_key_hash = Some(String::new());
    let resolved = resolve_team(&caller, &query, &lookup(), Some(fixture.client()))
        .await
        .unwrap();
    fixture.close().await;
    assert_eq!(resolved.scope.as_ref().api_keys, None);
}

#[tokio::test]
async fn team_resolve_missing_database_passes_team_error() {
    let caller = auth(r#"{"user_id":null,"user_role":"proxy_admin"}"#);
    let mut query = entity_query();
    query.entity_ids = Some(vec![String::from("team-a")]);
    let error = resolve_team(&caller, &query, &lookup(), None)
        .await
        .unwrap_err();
    let ScopesError::Team(raised) = error else {
        panic!("expected a team error");
    };
    assert!(matches!(raised, TeamActivityError::Internal { .. }));
}

#[test]
fn resolver_const_user_matches_litellm() {
    assert_eq!(USER_RESOLVER.entity, Entity::User);
    assert_eq!(USER_RESOLVER.entity.name(), "user");
    assert_eq!(USER_RESOLVER.table, DailyActivityTable::User);
    assert_eq!(USER_RESOLVER.entity_id_field, "user_id");
    assert_eq!(USER_RESOLVER.route_prefixes, ["/user"].as_slice());
    assert_eq!(
        USER_RESOLVER.tags,
        ["Budget & Spend Tracking", "Internal User management"].as_slice()
    );
    let include_entity_breakdown = USER_RESOLVER.include_entity_breakdown;
    assert!(!include_entity_breakdown);
    let names = USER_RESOLVER.operation_names;
    assert_eq!(names.aggregated, "get_user_daily_activity_aggregated");
    assert_eq!(names.search, "get_user_daily_activity_aggregated_search");
    assert_eq!(names.key_page, "get_user_daily_activity_aggregated_keys");
    assert_eq!(
        names.model_top_keys,
        "get_user_daily_activity_model_top_keys"
    );
    assert_eq!(names.export, "get_user_daily_activity_export");
    assert_eq!(
        names.cache_leakage_keys,
        Some("get_user_daily_activity_cache_leakage_keys")
    );
}

#[test]
fn resolver_const_team_matches_litellm() {
    assert_eq!(TEAM_RESOLVER.entity, Entity::Team);
    assert_eq!(TEAM_RESOLVER.entity.name(), "team");
    assert_eq!(TEAM_RESOLVER.table, DailyActivityTable::Team);
    assert_eq!(TEAM_RESOLVER.entity_id_field, "team_id");
    assert_eq!(TEAM_RESOLVER.route_prefixes, ["/team"].as_slice());
    assert_eq!(TEAM_RESOLVER.tags, ["team management"].as_slice());
    let include_entity_breakdown = TEAM_RESOLVER.include_entity_breakdown;
    assert!(include_entity_breakdown);
    let names = TEAM_RESOLVER.operation_names;
    assert_eq!(names.aggregated, "get_team_daily_activity_aggregated");
    assert_eq!(names.search, "get_team_daily_activity_aggregated_search");
    assert_eq!(names.key_page, "get_team_daily_activity_aggregated_keys");
    assert_eq!(
        names.model_top_keys,
        "get_team_daily_activity_model_top_keys"
    );
    assert_eq!(names.export, "get_team_daily_activity_export");
    assert_eq!(names.cache_leakage_keys, None);
}

#[test]
fn resolver_const_entities_name_every_variant() {
    assert_eq!(Entity::User.name(), "user");
    assert_eq!(Entity::Team.name(), "team");
    assert_eq!(Entity::Tag.name(), "tag");
    assert_eq!(Entity::Organization.name(), "organization");
    assert_eq!(Entity::Customer.name(), "customer");
    assert_eq!(Entity::Agent.name(), "agent");
}
