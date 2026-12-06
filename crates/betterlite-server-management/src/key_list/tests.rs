#![cfg(test)]

mod support;

use std::sync::Mutex;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::key_list::aliases::run_aliases;
use crate::key_list::list::run_list;
use crate::key_list::query::{
    AliasesParams, KeyFlag, ValidationBody, parse_aliases_query, parse_key_list_query,
};
use crate::key_query_plan::filters::{KeyColumn, KeyScalar, Where};
use crate::key_query_plan::plan::KeyTable;
use crate::key_query_plan::response::KeyListEntry;
use crate::key_query_plan::sort::{SortBy, SortColumn, SortOrder};
use crate::key_query_plan::sql::SqlValue;

use support::{
    FakeAliasScope, FakeAliasStore, FakeScope, FakeSource, ScopeFault, SourceFault, admin,
    defaults, entry_fields, equals, fixed_now, holds, internal, key_row, names_column,
    only_count_query, only_page_query, only_plan, substring, text,
};

#[test]
fn list_query_defaults() {
    let params = defaults();
    assert_eq!(params.page, 1);
    assert_eq!(params.size, 10);
    assert_eq!(params.user_id, None);
    assert_eq!(params.team_id, None);
    assert_eq!(params.organization_id, None);
    assert_eq!(params.key_hash, None);
    assert_eq!(params.key_alias, None);
    assert_eq!(params.search, None);
    assert_eq!(params.return_full_object, KeyFlag(false));
    assert_eq!(params.include_team_keys, KeyFlag(false));
    assert_eq!(params.include_created_by_keys, KeyFlag(false));
    assert_eq!(params.sort_by, None);
    assert_eq!(params.sort_order, "desc");
    assert!(params.expand.is_empty());
    assert_eq!(params.status, None);
    assert_eq!(params.project_id, None);
    assert_eq!(params.access_group_id, None);
    assert_eq!(params.agent_id, None);
    assert_eq!(params.substring_matching, KeyFlag(false));
    assert_eq!(params.expires, None);
}

#[test]
fn list_pagination_422() {
    let page = parse_key_list_query("page=0").unwrap_err();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].kind, "greater_than_equal");
    assert_eq!(page[0].loc, ["query", "page"]);
    assert_eq!(page[0].msg, "Input should be greater than or equal to 1");
    // public_validation_errors keeps type, loc and msg only, so the wire body has no input or ctx
    let wire = serde_json::to_value(ValidationBody { detail: page }).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "detail": [{
                "type": "greater_than_equal",
                "loc": ["query", "page"],
                "msg": "Input should be greater than or equal to 1",
            }],
        })
    );
    let size = parse_key_list_query("size=101").unwrap_err();
    assert_eq!(size[0].kind, "less_than_equal");
    assert_eq!(size[0].msg, "Input should be less than or equal to 100");
    let text = parse_key_list_query("page=abc").unwrap_err();
    assert_eq!(text[0].kind, "int_parsing");
    assert_eq!(
        text[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
    let both = parse_key_list_query("size=0&page=abc").unwrap_err();
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].loc, ["query", "page"]);
    assert_eq!(both[1].loc, ["query", "size"]);
    let flag = parse_key_list_query("return_full_object=maybe").unwrap_err();
    assert_eq!(flag[0].kind, "bool_parsing");
    assert_eq!(flag[0].loc, ["query", "return_full_object"]);
    assert_eq!(
        flag[0].msg,
        "Input should be a valid boolean, unable to interpret input"
    );
}

#[test]
fn list_query_parsing_forms() {
    assert_eq!(parse_key_list_query("page=1&page=2").unwrap().page, 2);
    assert_eq!(
        parse_key_list_query("expand=a&expand=b").unwrap().expand,
        ["a", "b"]
    );
    assert_eq!(
        parse_key_list_query("return_full_object=true")
            .unwrap()
            .return_full_object,
        KeyFlag(true)
    );
    assert_eq!(
        parse_key_list_query("substring_matching=false")
            .unwrap()
            .substring_matching,
        KeyFlag(false)
    );
    assert_eq!(parse_key_list_query("size=100").unwrap().size, 100);
    // the declared int type holds only integer text, not pydantic's Python-side coercions
    let decimal = parse_key_list_query("page=1.0").unwrap_err();
    assert_eq!(decimal[0].kind, "int_parsing");
    let grouped = parse_key_list_query("page=1_0").unwrap_err();
    assert_eq!(grouped[0].kind, "int_parsing");
}

#[test]
fn aliases_query_parsing() {
    let params = parse_aliases_query("page=2&size=10&search=alp&team_id=team-a").unwrap();
    assert_eq!(params.page, 2);
    assert_eq!(params.size, 10);
    assert_eq!(params.search.as_deref(), Some("alp"));
    assert_eq!(params.team_id.as_deref(), Some("team-a"));
}

#[tokio::test]
async fn list_selector_forwarding() {
    let source = FakeSource {
        total: 1,
        page_fault: None,
        count_fault: None,
        plans: Mutex::new(Vec::new()),
        rows: vec![key_row("alice")],
        users: vec![serde_json::from_str::<LiteLLMUserTable>(r#"{"user_id":"alice"}"#).unwrap()],
    };
    let scope = FakeScope::default();
    let raw = "page=2&size=25&user_id=alice&team_id=team-a&organization_id=org-1&key_hash=hash-1&key_alias=alias-1&search=needle&sort_by=spend&sort_order=asc&expand=user&return_full_object=true&status=active&project_id=proj&access_group_id=group&agent_id=agent&expires=active";
    let params = parse_key_list_query(raw).unwrap();
    let response = run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    let plan = only_plan(&source);
    assert_eq!(plan.table, KeyTable::Live);
    assert_eq!(plan.skip, 25);
    assert_eq!(plan.take, 25);
    assert_eq!(
        plan.sort,
        [SortBy {
            column: SortColumn::Spend,
            order: SortOrder::Asc,
        }]
    );
    let clause = &plan.where_clause;
    assert!(holds(clause, &equals(KeyColumn::UserId, "alice")));
    assert!(holds(clause, &equals(KeyColumn::TeamId, "team-a")));
    assert!(holds(clause, &equals(KeyColumn::OrganizationId, "org-1")));
    assert!(holds(clause, &equals(KeyColumn::Token, "hash-1")));
    assert!(holds(clause, &equals(KeyColumn::KeyAlias, "alias-1")));
    assert!(holds(clause, &equals(KeyColumn::ProjectId, "proj")));
    assert!(holds(clause, &substring(KeyColumn::KeyAlias, "needle")));
    let access = Where::HasSome(KeyColumn::AccessGroupIds, vec![String::from("group")]);
    assert!(holds(clause, &access));
    assert!(holds(clause, &equals(KeyColumn::AgentId, "agent")));
    let blocked = Where::Equals(KeyColumn::Blocked, KeyScalar::Bool(false));
    assert!(holds(clause, &blocked));
    assert!(holds(clause, &Where::IsNull(KeyColumn::Expires)));
    // expand=user reaches the helper, which attaches the owner object it looks up
    assert_eq!(response.keys.len(), 1);
    assert!(matches!(response.keys[0], KeyListEntry::Auth(_)));
    let fields = entry_fields(&response.keys[0]);
    let Some(JsonData::Object(user)) = fields.get("user") else {
        panic!("expand=user attaches the owner's user object");
    };
    assert_eq!(
        user.get("user_id"),
        Some(&JsonData::String(String::from("alice")))
    );
    // return_full_object alone also answers objects, which expand=user would otherwise mask
    let full_source = FakeSource {
        total: 1,
        page_fault: None,
        count_fault: None,
        plans: Mutex::new(Vec::new()),
        rows: vec![key_row("alice")],
        users: vec![serde_json::from_str::<LiteLLMUserTable>(r#"{"user_id":"alice"}"#).unwrap()],
    };
    let full = parse_key_list_query("return_full_object=true").unwrap();
    let full_response = run_list(
        Some(&full_source),
        &FakeScope::default(),
        &admin(),
        full,
        fixed_now(),
    )
    .await
    .unwrap();
    assert!(matches!(full_response.keys[0], KeyListEntry::Auth(_)));
    let full_fields = entry_fields(&full_response.keys[0]);
    assert_eq!(full_fields.get("user"), Some(&JsonData::Null));
}

#[tokio::test]
async fn list_scope_selectors() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    let raw =
        "user_id=alice&team_id=team-a&organization_id=org-1&key_hash=hash-1&key_alias=alias-1";
    let params = parse_key_list_query(raw).unwrap();
    run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    assert_eq!(
        scope.selector_values(),
        [[
            Some(String::from("alice")),
            Some(String::from("team-a")),
            Some(String::from("org-1")),
            Some(String::from("alias-1")),
            Some(String::from("hash-1")),
        ]]
    );
}

#[tokio::test]
async fn list_sort_error() {
    let source = FakeSource {
        total: 0,
        page_fault: Some(SourceFault::Sort),
        count_fault: None,
        plans: Mutex::new(Vec::new()),
        rows: Vec::new(),
        users: Vec::new(),
    };
    let error = run_list(
        Some(&source),
        &FakeScope::default(),
        &admin(),
        defaults(),
        fixed_now(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "400");
    assert!(error.message.contains("Invalid sort order"));
}

#[tokio::test]
async fn list_query_database_error() {
    let source = FakeSource {
        total: 0,
        page_fault: Some(SourceFault::Database),
        count_fault: None,
        plans: Mutex::new(Vec::new()),
        rows: Vec::new(),
        users: Vec::new(),
    };
    let error = run_list(
        Some(&source),
        &FakeScope::default(),
        &admin(),
        defaults(),
        fixed_now(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.code, "500");
    assert!(error.message.starts_with("Authentication Error, "));
}

#[tokio::test]
async fn list_invalid_status() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    let mut params = defaults();
    params.status = Some(String::from("bogus"));
    let error = run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "400");
    assert!(error.message.contains("Invalid status value"));
    assert!(scope.calls().is_empty());
    assert!(source.plans().is_empty());
}

#[tokio::test]
async fn list_invalid_expires() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    let mut params = defaults();
    params.expires = Some(String::from("soon"));
    let error = run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "400");
    assert!(error.message.contains("Invalid expires value"));
    assert!(scope.calls().is_empty());
}

#[tokio::test]
async fn list_validation_before_scope() {
    let source = FakeSource::default();
    let scope = FakeScope {
        fault: Some(ScopeFault::Denied),
        user: false,
        teams: Vec::new(),
        member: Vec::new(),
        admin: Vec::new(),
        permitted: Vec::new(),
        calls: Mutex::new(Vec::new()),
        selectors: Mutex::new(Vec::new()),
    };
    let mut params = defaults();
    params.status = Some(String::from("bogus"));
    params.expires = Some(String::from("soon"));
    let error = run_list(
        Some(&source),
        &scope,
        &internal("alice"),
        params,
        fixed_now(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "400");
    assert!(error.message.contains("Invalid status value"));
    assert!(!error.message.contains("Invalid expires value"));
    assert!(scope.calls().is_empty());
}

#[tokio::test]
async fn list_team_fetch_once() {
    let source = FakeSource::default();
    let both = FakeScope::default();
    let params =
        parse_key_list_query("include_team_keys=true&include_created_by_keys=true").unwrap();
    run_list(
        Some(&source),
        &both,
        &internal("alice"),
        params,
        fixed_now(),
    )
    .await
    .unwrap();
    assert_eq!(both.calls(), ["validate", "teams"]);
    let creator = FakeScope::default();
    let params = parse_key_list_query("include_created_by_keys=true").unwrap();
    run_list(
        Some(&source),
        &creator,
        &internal("alice"),
        params,
        fixed_now(),
    )
    .await
    .unwrap();
    assert_eq!(creator.calls(), ["validate", "teams"]);
    let neither = FakeScope::default();
    run_list(
        Some(&source),
        &neither,
        &internal("alice"),
        defaults(),
        fixed_now(),
    )
    .await
    .unwrap();
    assert_eq!(neither.calls(), ["validate"]);
}

#[tokio::test]
async fn list_creator_member_scope() {
    let source = FakeSource::default();
    let scope = FakeScope {
        fault: None,
        user: true,
        teams: Vec::new(),
        member: vec![String::from("team-member")],
        admin: vec![String::from("team-admin")],
        permitted: Vec::new(),
        calls: Mutex::new(Vec::new()),
        selectors: Mutex::new(Vec::new()),
    };
    let mut params = defaults();
    params.include_created_by_keys = KeyFlag(true);
    run_list(
        Some(&source),
        &scope,
        &internal("alice"),
        params,
        fixed_now(),
    )
    .await
    .unwrap();
    let clause = only_plan(&source).where_clause;
    assert!(holds(
        clause.as_slice(),
        &equals(KeyColumn::CreatedBy, "alice")
    ));
    let member = Where::In(KeyColumn::TeamId, vec![String::from("team-member")]);
    assert!(holds(clause.as_slice(), &member));
    assert!(holds(clause.as_slice(), &Where::IsNull(KeyColumn::UserId)));
    let foreign = Where::In(KeyColumn::TeamId, vec![String::from("team-admin")]);
    assert!(!holds(clause.as_slice(), &foreign));
}

#[tokio::test]
async fn list_permission_team_union() {
    let source = FakeSource::default();
    let scope = FakeScope {
        fault: None,
        user: false,
        teams: Vec::new(),
        member: Vec::new(),
        admin: vec![String::from("team-admin")],
        permitted: vec![String::from("team-permitted"), String::from("team-admin")],
        calls: Mutex::new(Vec::new()),
        selectors: Mutex::new(Vec::new()),
    };
    let mut params = defaults();
    params.include_team_keys = KeyFlag(true);
    run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    let clause = only_plan(&source).where_clause;
    let union = vec![String::from("team-admin"), String::from("team-permitted")];
    assert!(holds(
        clause.as_slice(),
        &Where::In(KeyColumn::TeamId, union)
    ));
    let plain = FakeSource::default();
    let only_admin = FakeScope {
        fault: None,
        user: false,
        teams: Vec::new(),
        member: Vec::new(),
        admin: vec![String::from("team-admin")],
        permitted: Vec::new(),
        calls: Mutex::new(Vec::new()),
        selectors: Mutex::new(Vec::new()),
    };
    let mut params = defaults();
    params.include_team_keys = KeyFlag(true);
    run_list(Some(&plain), &only_admin, &admin(), params, fixed_now())
        .await
        .unwrap();
    let clause = only_plan(&plain).where_clause;
    let only = vec![String::from("team-admin")];
    assert!(holds(
        clause.as_slice(),
        &Where::In(KeyColumn::TeamId, only)
    ));
    assert_eq!(only_admin.calls(), ["validate", "teams"]);
}

#[tokio::test]
async fn list_default_self() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    run_list(
        Some(&source),
        &scope,
        &internal("alice"),
        defaults(),
        fixed_now(),
    )
    .await
    .unwrap();
    assert!(holds(
        only_plan(&source).where_clause.as_slice(),
        &equals(KeyColumn::UserId, "alice")
    ));
    let empty = FakeSource::default();
    let mut params = defaults();
    params.user_id = Some(String::new());
    run_list(
        Some(&empty),
        &scope,
        &internal("alice"),
        params,
        fixed_now(),
    )
    .await
    .unwrap();
    assert!(holds(
        only_plan(&empty).where_clause.as_slice(),
        &equals(KeyColumn::UserId, "alice")
    ));
}

#[tokio::test]
async fn list_admin_unscoped() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    run_list(Some(&source), &scope, &admin(), defaults(), fixed_now())
        .await
        .unwrap();
    let clause = only_plan(&source).where_clause;
    assert!(!names_column(clause.as_slice(), KeyColumn::UserId));
    let empty = FakeSource::default();
    let mut params = defaults();
    params.user_id = Some(String::new());
    run_list(Some(&empty), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    assert!(!names_column(
        only_plan(&empty).where_clause.as_slice(),
        KeyColumn::UserId
    ));
    let scoped = FakeSource::default();
    let mut params = defaults();
    params.user_id = Some(String::from("bob"));
    run_list(Some(&scoped), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    assert!(holds(
        only_plan(&scoped).where_clause.as_slice(),
        &equals(KeyColumn::UserId, "bob")
    ));
}

#[tokio::test]
async fn list_user_exact_default() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    let params = parse_key_list_query("user_id=alice").unwrap();
    run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    let clause = only_plan(&source).where_clause;
    assert!(holds(
        clause.as_slice(),
        &equals(KeyColumn::UserId, "alice")
    ));
    assert!(!holds(
        clause.as_slice(),
        &substring(KeyColumn::UserId, "alice")
    ));
}

#[tokio::test]
async fn list_admin_user_substring() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    let params = parse_key_list_query("user_id=alice&substring_matching=true").unwrap();
    run_list(Some(&source), &scope, &admin(), params, fixed_now())
        .await
        .unwrap();
    let clause = only_plan(&source).where_clause;
    assert!(holds(
        clause.as_slice(),
        &substring(KeyColumn::UserId, "alice")
    ));
    assert!(!holds(
        clause.as_slice(),
        &equals(KeyColumn::UserId, "alice")
    ));
}

#[tokio::test]
async fn list_member_alias_substring() {
    let source = FakeSource::default();
    let scope = FakeScope::default();
    let params = parse_key_list_query("key_alias=team&substring_matching=true").unwrap();
    run_list(
        Some(&source),
        &scope,
        &internal("alice"),
        params,
        fixed_now(),
    )
    .await
    .unwrap();
    let clause = only_plan(&source).where_clause;
    assert!(holds(
        clause.as_slice(),
        &equals(KeyColumn::UserId, "alice")
    ));
    assert!(holds(
        clause.as_slice(),
        &substring(KeyColumn::KeyAlias, "team")
    ));
    assert!(!holds(
        clause.as_slice(),
        &substring(KeyColumn::UserId, "alice")
    ));
}

#[tokio::test]
async fn list_scope_error_shape() {
    let source = FakeSource::default();
    let scope = FakeScope {
        fault: Some(ScopeFault::Denied),
        user: false,
        teams: Vec::new(),
        member: Vec::new(),
        admin: Vec::new(),
        permitted: Vec::new(),
        calls: Mutex::new(Vec::new()),
        selectors: Mutex::new(Vec::new()),
    };
    let error = run_list(
        Some(&source),
        &scope,
        &internal("alice"),
        defaults(),
        fixed_now(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_type, "bad_request_error");
    assert_eq!(error.param, Some(String::from("team_id")));
    assert_eq!(error.code, "403");
    assert_eq!(
        error.message,
        "You are not authorized to check this team's keys"
    );
    assert!(source.plans().is_empty());
}

#[tokio::test]
async fn list_filter_error_shape() {
    let source = FakeSource::default();
    let scope = FakeScope {
        fault: Some(ScopeFault::Forbidden),
        user: false,
        teams: Vec::new(),
        member: Vec::new(),
        admin: Vec::new(),
        permitted: Vec::new(),
        calls: Mutex::new(Vec::new()),
        selectors: Mutex::new(Vec::new()),
    };
    let error = run_list(
        Some(&source),
        &scope,
        &internal("alice"),
        defaults(),
        fixed_now(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "403");
    assert!(
        error
            .message
            .contains("You are not allowed to access this key's info")
    );
}

#[tokio::test]
async fn list_database_error() {
    let scope = FakeScope::default();
    let mut params = defaults();
    params.status = Some(String::from("bogus"));
    let error = run_list::<FakeSource, _>(None, &scope, &admin(), params, fixed_now())
        .await
        .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "500");
    assert!(error.message.starts_with("Authentication Error, "));
    assert!(scope.calls().is_empty());
}

#[tokio::test]
async fn aliases_defaults() {
    let store = FakeAliasStore {
        total: Some(2),
        rows: vec![String::from("alpha"), String::from("beta")],
        fail: false,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let scope = FakeAliasScope::default();
    let response = run_aliases(
        Some(&store),
        &scope,
        &admin(),
        parse_aliases_query("").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.aliases, ["alpha", "beta"]);
    assert_eq!(response.total_count, 2);
    assert_eq!(response.current_page, 1);
    assert_eq!(response.total_pages, 1);
    assert_eq!(response.size, 50);
    let count = only_count_query(&store);
    assert_eq!(
        count.sql,
        "SELECT COUNT(*) AS count FROM \"LiteLLM_VerificationToken\" WHERE key_alias IS NOT NULL AND key_alias != '' AND (team_id IS NULL OR team_id != $1)"
    );
    assert_eq!(count.params, [text("litellm-dashboard")]);
    let page = only_page_query(&store);
    assert_eq!(
        page.sql,
        "SELECT key_alias FROM \"LiteLLM_VerificationToken\" WHERE key_alias IS NOT NULL AND key_alias != '' AND (team_id IS NULL OR team_id != $1) ORDER BY key_alias ASC LIMIT $2 OFFSET $3"
    );
    assert_eq!(
        page.params,
        [
            text("litellm-dashboard"),
            SqlValue::BigInt(50),
            SqlValue::BigInt(0)
        ]
    );
    assert!(scope.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn aliases_ui_session_exclusion() {
    let store = FakeAliasStore {
        total: Some(1),
        rows: vec![String::from("mine")],
        fail: false,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let scope = FakeAliasScope {
        params: vec![String::from("alice"), String::from("team-a")],
        where_parts: vec![String::from("(user_id = $2 OR team_id IN ($3))")],
        fail: false,
        calls: Mutex::new(Vec::new()),
    };
    let response = run_aliases(
        Some(&store),
        &scope,
        &internal("alice"),
        parse_aliases_query("").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.aliases, ["mine"]);
    let bound = scope.calls.lock().unwrap().clone();
    assert_eq!(bound, [vec![String::from("litellm-dashboard")]]);
    let page = only_page_query(&store);
    assert!(page.sql.contains("(team_id IS NULL OR team_id != $1)"));
    assert_eq!(
        page.params,
        [
            text("litellm-dashboard"),
            text("alice"),
            text("team-a"),
            SqlValue::BigInt(50),
            SqlValue::BigInt(0)
        ]
    );
    assert!(page.sql.ends_with("LIMIT $4 OFFSET $5"));
}

#[tokio::test]
async fn aliases_duplicate_rows_count() {
    let store = FakeAliasStore {
        total: Some(3),
        rows: vec![
            String::from("dup"),
            String::from("dup"),
            String::from("other"),
        ],
        fail: false,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let scope = FakeAliasScope::default();
    let response = run_aliases(
        Some(&store),
        &scope,
        &admin(),
        parse_aliases_query("").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.aliases, ["dup", "dup", "other"]);
    assert_eq!(response.total_count, 3);
    assert_eq!(response.total_pages, 1);
    let count = only_count_query(&store);
    assert!(count.sql.contains("COUNT(*)"));
    assert!(!count.sql.contains("DISTINCT"));
}

#[tokio::test]
async fn aliases_wildcards_and_bound_parameters() {
    let store = FakeAliasStore::default();
    let scope = FakeAliasScope::default();
    let params = AliasesParams {
        page: 1,
        size: 50,
        search: Some(String::from("50%_off")),
        team_id: Some(String::from("team-a")),
    };
    run_aliases(Some(&store), &scope, &admin(), params)
        .await
        .unwrap();
    let count = only_count_query(&store);
    assert!(count.sql.ends_with("key_alias ILIKE $2 AND team_id = $3"));
    assert_eq!(
        count.params,
        [text("litellm-dashboard"), text("%50%_off%"), text("team-a")]
    );
    let page = only_page_query(&store);
    assert!(page.sql.ends_with(
        "key_alias ILIKE $2 AND team_id = $3 ORDER BY key_alias ASC LIMIT $4 OFFSET $5"
    ));
    assert_eq!(
        page.params,
        [
            text("litellm-dashboard"),
            text("%50%_off%"),
            text("team-a"),
            SqlValue::BigInt(50),
            SqlValue::BigInt(0)
        ]
    );
    assert!(scope.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn aliases_team_intersection() {
    let store = FakeAliasStore {
        total: Some(1),
        rows: vec![String::from("team-alias")],
        fail: false,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let scope = FakeAliasScope::default();
    let params = AliasesParams {
        page: 1,
        size: 10,
        search: Some(String::from("team")),
        team_id: Some(String::from("team-a")),
    };
    let response = run_aliases(Some(&store), &scope, &admin(), params)
        .await
        .unwrap();
    assert_eq!(response.aliases, ["team-alias"]);
    let count = only_count_query(&store);
    assert_eq!(
        count.sql,
        "SELECT COUNT(*) AS count FROM \"LiteLLM_VerificationToken\" WHERE key_alias IS NOT NULL AND key_alias != '' AND (team_id IS NULL OR team_id != $1) AND key_alias ILIKE $2 AND team_id = $3"
    );
    assert_eq!(
        count.params,
        [text("litellm-dashboard"), text("%team%"), text("team-a")]
    );
}

#[tokio::test]
async fn aliases_empty_count() {
    let store = FakeAliasStore::default();
    let scope = FakeAliasScope::default();
    let response = run_aliases(
        Some(&store),
        &scope,
        &admin(),
        parse_aliases_query("").unwrap(),
    )
    .await
    .unwrap();
    assert!(response.aliases.is_empty());
    assert_eq!(response.total_count, 0);
    assert_eq!(response.total_pages, 0);
    assert_eq!(store.page_queries().len(), 1);
}

#[tokio::test]
async fn aliases_out_of_range_page() {
    let store = FakeAliasStore {
        total: Some(2),
        rows: Vec::new(),
        fail: false,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let scope = FakeAliasScope::default();
    let response = run_aliases(
        Some(&store),
        &scope,
        &admin(),
        parse_aliases_query("page=99").unwrap(),
    )
    .await
    .unwrap();
    assert!(response.aliases.is_empty());
    assert_eq!(response.current_page, 99);
    assert_eq!(response.total_pages, 1);
    let page = only_page_query(&store);
    assert!(page.sql.ends_with("LIMIT $2 OFFSET $3"));
    assert_eq!(page.params.last(), Some(&SqlValue::BigInt(4900)));
}

#[tokio::test]
async fn aliases_database_error() {
    let scope = FakeAliasScope::default();
    let error = run_aliases(None, &scope, &admin(), parse_aliases_query("").unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "500");
    assert!(error.message.starts_with("Authentication Error, "));
    assert!(scope.calls.lock().unwrap().is_empty());
    let failing = FakeAliasStore {
        total: None,
        rows: Vec::new(),
        fail: true,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let error = run_aliases(
        Some(&failing),
        &scope,
        &admin(),
        parse_aliases_query("").unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, Some(String::from("None")));
    assert_eq!(error.code, "500");
}

#[tokio::test]
async fn aliases_concurrent_change() {
    let store = FakeAliasStore {
        total: Some(0),
        rows: vec![String::from("late")],
        fail: false,
        count_queries: Mutex::new(Vec::new()),
        page_queries: Mutex::new(Vec::new()),
    };
    let scope = FakeAliasScope::default();
    let response = run_aliases(
        Some(&store),
        &scope,
        &admin(),
        parse_aliases_query("").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.total_count, 0);
    assert_eq!(response.total_pages, 0);
    assert_eq!(response.aliases, ["late"]);
    assert_eq!(store.count_queries().len(), 1);
    assert_eq!(store.page_queries().len(), 1);
}
