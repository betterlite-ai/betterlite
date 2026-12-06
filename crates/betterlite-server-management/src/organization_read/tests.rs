#![cfg(test)]

use std::sync::Mutex;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::budget_permission_rows::{JsonData, OrganizationMembership, Timestamp};
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use deadpool_postgres::PoolError;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use super::access::{OrgAccessCheck, OrganizationAccessFailure};
use super::caller::OrganizationCaller;
use super::error::{EMPTY_ORGANIZATIONS_DETAIL, NO_ACCESS_DETAIL, OrganizationReadError};
use super::projection::{RawOrganization, redact_member_passwords};
use super::query::{OrganizationQuery, OrganizationScope};
use super::read::{OrganizationReadStore, info_get_response, info_post_response, list_response};
use super::request::RequestValidationError;
use crate::member_request_contracts::organization::OrganizationTableWithMembers;

mod postgres;

#[derive(Default)]
struct ScriptedStore {
    memberships: Vec<String>,
    organizations: Vec<OrganizationTableWithMembers>,
    organization: Option<OrganizationTableWithMembers>,
    raw_organizations: Vec<RawOrganization>,
    calls: Mutex<Vec<String>>,
    queries: Mutex<Vec<OrganizationQuery>>,
}

#[async_trait]
impl OrganizationReadStore for ScriptedStore {
    async fn membership_organization_ids(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("membership:{user_id:?}"));
        Ok(self.memberships.clone())
    }

    async fn find_organizations(
        &self,
        query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
        self.calls.lock().unwrap().push("list".to_owned());
        self.queries.lock().unwrap().push(query.clone());
        Ok(self.organizations.clone())
    }

    async fn find_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError> {
        self.calls.lock().unwrap().push(organization_id.to_owned());
        let found = self
            .organization
            .as_ref()
            .filter(|row| row.table.organization_id.as_deref() == Some(organization_id))
            .cloned();
        Ok(found)
    }

    async fn find_organizations_by_ids(
        &self,
        organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("post:{organization_ids:?}"));
        let found = self
            .raw_organizations
            .iter()
            .filter(|row| organization_ids.iter().any(|id| id == &row.organization_id))
            .cloned()
            .collect();
        Ok(found)
    }
}

#[derive(Default)]
struct ScriptedAccess {
    denied: Vec<String>,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl OrgAccessCheck for ScriptedAccess {
    async fn verify(&self, organization_id: &str) -> Result<(), OrganizationAccessFailure> {
        self.calls.lock().unwrap().push(organization_id.to_owned());
        if self.denied.iter().any(|denied| denied == organization_id) {
            return Err(OrganizationAccessFailure::Denied);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum StoreFailure {
    AccessUnavailable,
    Outage,
    Other,
}

fn store_error(failure: StoreFailure) -> OrganizationReadError {
    match failure {
        StoreFailure::AccessUnavailable => OrganizationReadError::AccessUnavailable,
        StoreFailure::Outage => OrganizationReadError::Storage(DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Closed,
            },
        }),
        StoreFailure::Other => OrganizationReadError::Storage(DbError::Pool {
            source: PoolFailure {
                driver: PoolError::NoRuntimeSpecified,
            },
        }),
    }
}

struct FailingStore {
    failure: StoreFailure,
}

#[async_trait]
impl OrganizationReadStore for FailingStore {
    async fn membership_organization_ids(
        &self,
        _user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError> {
        Err(store_error(self.failure))
    }

    async fn find_organizations(
        &self,
        _query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
        Err(store_error(self.failure))
    }

    async fn find_organization(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError> {
        Err(store_error(self.failure))
    }

    async fn find_organizations_by_ids(
        &self,
        _organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError> {
        Err(store_error(self.failure))
    }
}

fn caller(user_id: Option<&str>, admin_view: bool) -> OrganizationCaller {
    OrganizationCaller {
        user_id: user_id.map(str::to_owned),
        admin_view,
    }
}

fn timestamp() -> Timestamp {
    Timestamp::Naive("2026-01-01T00:00:00".parse().expect("the test timestamp"))
}

fn organization_row(
    organization_id: &str,
    organization_alias: &str,
    members: Vec<OrganizationMembership>,
    teams: Vec<LiteLLMTeamTable>,
) -> OrganizationTableWithMembers {
    OrganizationTableWithMembers {
        table: OrganizationTable {
            organization_id: Some(organization_id.to_owned()),
            organization_alias: Some(organization_alias.to_owned()),
            budget_id: format!("budget-{organization_id}"),
            spend: Decimal::ZERO,
            metadata: None,
            models: Vec::new(),
            model_spend: OptionalPayload::default(),
            created_by: "system".to_owned(),
            updated_by: "system".to_owned(),
            users: None,
            litellm_budget_table: None,
            object_permission: None,
            object_permission_id: None,
        },
        members,
        teams,
        created_at: timestamp(),
        updated_at: timestamp(),
    }
}

fn membership(
    user_id: &str,
    organization_id: &str,
    user_role: Option<&str>,
    user: Option<JsonData>,
) -> OrganizationMembership {
    OrganizationMembership {
        user_id: user_id.to_owned(),
        organization_id: organization_id.to_owned(),
        user_role: user_role.map(str::to_owned),
        spend: Decimal::ZERO,
        budget_id: None,
        created_at: timestamp(),
        updated_at: timestamp(),
        user,
        litellm_budget_table: None,
        user_email: None,
    }
}

fn json_object(text: &str) -> Json {
    serde_json::from_str::<Json>(text).expect("the JSON fixture")
}

fn organization_from_json(text: &str) -> OrganizationTableWithMembers {
    OrganizationTableWithMembers::from_value(&json_object(text)).expect("the organization row")
}

fn raw_organization(text: &str) -> RawOrganization {
    serde_json::from_str::<RawOrganization>(text).expect("the raw organization row")
}

async fn answer(response: Response) -> (u16, Json) {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    let body = serde_json::from_slice::<Json>(&bytes).expect("the JSON body");
    (status, body)
}

async fn text_answer(response: Response) -> (u16, String) {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body");
    (status, String::from_utf8(bytes.to_vec()).expect("the text"))
}

fn object(value: &Json) -> &IndexMap<String, Json> {
    let Json::Object(fields) = value else {
        panic!("an object");
    };
    fields
}

fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    object(value).get(name).expect("the field")
}

fn list(value: &Json) -> &[Json] {
    let Json::List(items) = value else {
        panic!("a list");
    };
    items
}

fn text(value: &Json) -> &str {
    let Json::Text(text) = value else {
        panic!("a string");
    };
    text
}

fn assert_calls(store: &ScriptedStore, expected: &[&str]) {
    let actual = store.calls.lock().unwrap().clone();
    let wanted: Vec<String> = expected.iter().map(|value| (*value).to_owned()).collect();
    assert_eq!(actual, wanted);
}

fn post_body(organizations: &[&str]) -> Json {
    let items: Vec<Json> = organizations
        .iter()
        .map(|id| Json::Text((*id).to_owned()))
        .collect();
    let mut fields = IndexMap::new();
    fields.insert("organizations".to_owned(), Json::List(items));
    Json::Object(fields)
}

const INFO_RELATIONS: &str = r#"{
  "organization_id": "o1",
  "organization_alias": "acme",
  "budget_id": "b1",
  "metadata": {},
  "models": [],
  "spend": 0.0,
  "model_spend": {},
  "created_by": "system",
  "updated_by": "system",
  "created_at": "2026-01-01T00:00:00",
  "updated_at": "2026-01-01T00:00:00",
  "litellm_budget_table": {"budget_id": "b1"},
  "members": [{
    "user_id": "u1",
    "organization_id": "o1",
    "user_role": "org_admin",
    "spend": 0.0,
    "created_at": "2026-01-01T00:00:00",
    "updated_at": "2026-01-01T00:00:00",
    "user": {"user_id": "u1", "user_email": "member@example.com", "password": "hashed"}
  }],
  "teams": [{"team_id": "t1", "team_alias": "team one"}],
  "object_permission": {"object_permission_id": "op1"}
}"#;

const ONE_RAW_ORGANIZATION: &str = r#"{
  "organization_id": "o1",
  "organization_alias": "acme",
  "budget_id": "b1",
  "metadata": {},
  "models": [],
  "spend": 0.0,
  "model_spend": {},
  "object_permission_id": null,
  "created_at": "2026-01-01T00:00:00",
  "created_by": "system",
  "updated_at": "2026-01-01T00:00:00",
  "updated_by": "system",
  "litellm_budget_table": {
    "budget_id": "b1",
    "created_at": "2026-01-01T00:00:00",
    "created_by": "system",
    "updated_at": "2026-01-01T00:00:00",
    "updated_by": "system"
  },
  "teams": null,
  "users": null,
  "keys": null,
  "members": null,
  "object_permission": null
}"#;

const SECOND_RAW_ORGANIZATION: &str = r#"{
  "organization_id": "o2",
  "organization_alias": "beta",
  "budget_id": "b1",
  "metadata": {},
  "models": [],
  "spend": 0.0,
  "model_spend": {},
  "object_permission_id": null,
  "created_at": "2026-01-01T00:00:00",
  "created_by": "system",
  "updated_at": "2026-01-01T00:00:00",
  "updated_by": "system",
  "litellm_budget_table": null,
  "teams": null,
  "users": null,
  "keys": null,
  "members": null,
  "object_permission": null
}"#;

#[tokio::test]
async fn no_database_500_all_routes() {
    let caller = caller(Some("u1"), true);
    let access = ScriptedAccess::default();
    let expected = (
        500_u16,
        json_object(r#"{"detail":{"error":"No db connected"}}"#),
    );
    assert_eq!(
        answer(list_response(None, Some(&caller), None).await).await,
        expected
    );
    assert_eq!(
        answer(info_get_response(None, &access, Some(&caller), Some("organization_id=o1")).await)
            .await,
        expected
    );
    let body = post_body(&["o1"]);
    assert_eq!(
        answer(info_post_response(None, &access, Some(&caller), &body).await).await,
        expected
    );
    assert!(access.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::access_unavailable(StoreFailure::AccessUnavailable)]
#[case::storage_without_outage(StoreFailure::Other)]
#[tokio::test]
async fn store_failure_returns_internal_500(#[case] failure: StoreFailure) {
    let store = FailingStore { failure };
    let caller = caller(Some("u1"), true);
    let (status, body) = answer(list_response(Some(&store), Some(&caller), None).await).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        json_object(
            r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
        )
    );
}

#[tokio::test]
async fn storage_outage_returns_503() {
    let store = FailingStore {
        failure: StoreFailure::Outage,
    };
    let caller = caller(Some("u1"), true);
    let (status, body) = answer(list_response(Some(&store), Some(&caller), None).await).await;
    assert_eq!(status, 503);
    assert_eq!(
        body,
        json_object(
            r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#
        )
    );
}

#[tokio::test]
async fn list_admin_viewer() {
    let store = ScriptedStore {
        memberships: Vec::new(),
        organizations: vec![
            organization_row("o1", "alpha", Vec::new(), Vec::new()),
            organization_row("o2", "beta", Vec::new(), Vec::new()),
        ],
        organization: None,
        raw_organizations: Vec::new(),
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let caller = caller(None, true);
    let (status, body) = answer(list_response(Some(&store), Some(&caller), None).await).await;
    assert_eq!(status, 200);
    let rows = list(&body);
    assert_eq!(rows.len(), 2);
    assert_eq!(text(field(&rows[0], "organization_id")), "o1");
    assert_eq!(text(field(&rows[1], "organization_alias")), "beta");
    assert_calls(&store, &["list"]);
    let queries = store.queries.lock().unwrap();
    assert_eq!(queries[0].scope, OrganizationScope::All);
    assert_eq!(queries[0].alias, None);
}

#[tokio::test]
async fn list_exact_id_and_alias_contains() {
    let store = ScriptedStore::default();
    let caller = caller(Some("u1"), true);
    let (status, body) = answer(
        list_response(
            Some(&store),
            Some(&caller),
            Some("org_id=o1&org_alias=AcmE"),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert!(list(&body).is_empty());
    let queries = store.queries.lock().unwrap();
    assert_eq!(queries[0].scope, OrganizationScope::Exact("o1".to_owned()));
    assert_eq!(queries[0].alias, Some("AcmE".to_owned()));
}

#[tokio::test]
async fn list_empty_filters() {
    let store = ScriptedStore::default();
    let caller = caller(Some("u1"), true);
    let (status, body) =
        answer(list_response(Some(&store), Some(&caller), Some("org_id=&org_alias=")).await).await;
    assert_eq!(status, 200);
    assert!(list(&body).is_empty());
    let queries = store.queries.lock().unwrap();
    assert_eq!(queries[0].scope, OrganizationScope::All);
    assert_eq!(queries[0].alias, None);
}

#[tokio::test]
async fn list_member_scope() {
    let store = ScriptedStore {
        memberships: vec!["o1".to_owned(), "o2".to_owned()],
        organizations: Vec::new(),
        organization: None,
        raw_organizations: Vec::new(),
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let caller = caller(Some("u1"), false);
    let (status, body) =
        answer(list_response(Some(&store), Some(&caller), Some("org_alias=acme")).await).await;
    assert_eq!(status, 200);
    assert!(list(&body).is_empty());
    assert_calls(&store, &["membership:Some(\"u1\")", "list"]);
    let queries = store.queries.lock().unwrap();
    assert_eq!(
        queries[0].scope,
        OrganizationScope::In(vec!["o1".to_owned(), "o2".to_owned()])
    );
    assert_eq!(queries[0].alias, Some("acme".to_owned()));
}

#[tokio::test]
async fn list_foreign_org_empty() {
    let store = ScriptedStore {
        memberships: vec!["o1".to_owned()],
        organizations: Vec::new(),
        organization: None,
        raw_organizations: Vec::new(),
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let caller = caller(Some("u1"), false);
    let (status, body) = answer(
        list_response(
            Some(&store),
            Some(&caller),
            Some("org_id=o2&org_alias=acme"),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert!(list(&body).is_empty());
    assert_calls(&store, &["membership:Some(\"u1\")"]);
    assert!(store.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn list_no_membership_empty() {
    let store = ScriptedStore::default();
    let caller = caller(Some("u1"), false);
    let (status, body) =
        answer(list_response(Some(&store), Some(&caller), Some("org_id=o1")).await).await;
    assert_eq!(status, 200);
    assert!(list(&body).is_empty());
    assert_calls(&store, &["membership:Some(\"u1\")"]);
    assert!(store.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn get_org_admin_allowed() {
    let store = ScriptedStore {
        memberships: Vec::new(),
        organizations: Vec::new(),
        organization: Some(organization_row("o1", "acme", Vec::new(), Vec::new())),
        raw_organizations: Vec::new(),
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), false);
    let (status, body) = answer(
        info_get_response(
            Some(&store),
            &access,
            Some(&caller),
            Some("organization_id=o1"),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(text(field(&body, "organization_id")), "o1");
    assert_eq!(text(field(&body, "budget_id")), "budget-o1");
    assert_eq!(*access.calls.lock().unwrap(), vec!["o1".to_owned()]);
    assert_calls(&store, &["o1"]);
}

#[tokio::test]
async fn get_regular_member_403() {
    let store = ScriptedStore {
        memberships: Vec::new(),
        organizations: Vec::new(),
        organization: Some(organization_row("o1", "acme", Vec::new(), Vec::new())),
        raw_organizations: Vec::new(),
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let access = ScriptedAccess {
        denied: vec!["o1".to_owned()],
        calls: Mutex::new(Vec::new()),
    };
    let caller = caller(Some("u1"), false);
    let (status, body) = answer(
        info_get_response(
            Some(&store),
            &access,
            Some(&caller),
            Some("organization_id=o1"),
        )
        .await,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        body,
        json_object(r#"{"detail":"You do not have access to this organization"}"#)
    );
    assert_eq!(text(field(&body, "detail")), NO_ACCESS_DETAIL);
    assert_eq!(*access.calls.lock().unwrap(), vec!["o1".to_owned()]);
    assert_calls(&store, &[]);
}

#[tokio::test]
async fn get_missing_org_404() {
    let store = ScriptedStore::default();
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), false);
    let (status, body) = answer(
        info_get_response(
            Some(&store),
            &access,
            Some(&caller),
            Some("organization_id=o1"),
        )
        .await,
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        json_object(r#"{"detail":{"error":"Organization not found"}}"#)
    );
    assert_calls(&store, &["o1"]);
}

#[tokio::test]
async fn get_relations() {
    let store = ScriptedStore {
        memberships: Vec::new(),
        organizations: Vec::new(),
        organization: Some(organization_from_json(INFO_RELATIONS)),
        raw_organizations: Vec::new(),
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let access = ScriptedAccess::default();
    let caller = caller(None, true);
    let (status, body) = answer(
        info_get_response(
            Some(&store),
            &access,
            Some(&caller),
            Some("organization_id=o1"),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        text(field(field(&body, "litellm_budget_table"), "budget_id")),
        "b1"
    );
    let members = list(field(&body, "members"));
    assert_eq!(members.len(), 1);
    assert_eq!(text(field(&members[0], "user_email")), "member@example.com");
    let user = field(&members[0], "user");
    assert_eq!(text(field(user, "user_id")), "u1");
    assert_eq!(field(user, "password"), &Json::Null);
    assert_eq!(
        text(field(&list(field(&body, "teams"))[0], "team_id")),
        "t1"
    );
    assert_eq!(
        text(field(
            field(&body, "object_permission"),
            "object_permission_id"
        )),
        "op1"
    );
    assert_eq!(field(&body, "users"), &Json::Null);
}

#[tokio::test]
async fn post_empty_ids_400() {
    let store = ScriptedStore::default();
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), true);
    let body = post_body(&[]);
    let (status, answer_body) =
        answer(info_post_response(Some(&store), &access, Some(&caller), &body).await).await;
    assert_eq!(status, 400);
    assert_eq!(
        text(field(field(&answer_body, "detail"), "error")),
        EMPTY_ORGANIZATIONS_DETAIL
    );
    assert!(access.calls.lock().unwrap().is_empty());
    assert_calls(&store, &[]);
}

#[tokio::test]
async fn post_checks_all_ids_before_query() {
    let store = ScriptedStore::default();
    let access = ScriptedAccess {
        denied: vec!["o2".to_owned()],
        calls: Mutex::new(Vec::new()),
    };
    let caller = caller(Some("u1"), false);
    let body = post_body(&["o1", "o2"]);
    let (status, answer_body) =
        answer(info_post_response(Some(&store), &access, Some(&caller), &body).await).await;
    assert_eq!(status, 403);
    assert_eq!(text(field(&answer_body, "detail")), NO_ACCESS_DETAIL);
    assert_eq!(
        *access.calls.lock().unwrap(),
        vec!["o1".to_owned(), "o2".to_owned()]
    );
    assert_calls(&store, &[]);

    let stop_access = ScriptedAccess {
        denied: vec!["o1".to_owned()],
        calls: Mutex::new(Vec::new()),
    };
    let (stop_status, _) =
        answer(info_post_response(Some(&store), &stop_access, Some(&caller), &body).await).await;
    assert_eq!(stop_status, 403);
    assert_eq!(*stop_access.calls.lock().unwrap(), vec!["o1".to_owned()]);
    assert_calls(&store, &[]);
}

#[tokio::test]
async fn post_budget_only() {
    let store = ScriptedStore {
        memberships: Vec::new(),
        organizations: Vec::new(),
        organization: None,
        raw_organizations: vec![raw_organization(ONE_RAW_ORGANIZATION)],
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), true);
    let body = post_body(&["o1"]);
    let (status, answer_body) =
        answer(info_post_response(Some(&store), &access, Some(&caller), &body).await).await;
    assert_eq!(status, 200);
    let rows = list(&answer_body);
    assert_eq!(rows.len(), 1);
    assert_eq!(text(field(&rows[0], "organization_id")), "o1");
    let budget = field(&rows[0], "litellm_budget_table");
    assert_eq!(text(field(budget, "budget_id")), "b1");
    assert_eq!(field(budget, "organization"), &Json::Null);
    assert_eq!(field(&rows[0], "members"), &Json::Null);
    assert_eq!(field(&rows[0], "teams"), &Json::Null);
    assert!(object(&rows[0]).get("created_at").is_some());
}

#[tokio::test]
async fn post_omits_unknown_and_deduplicates() {
    let store = ScriptedStore {
        memberships: Vec::new(),
        organizations: Vec::new(),
        organization: None,
        raw_organizations: vec![
            raw_organization(ONE_RAW_ORGANIZATION),
            raw_organization(SECOND_RAW_ORGANIZATION),
        ],
        calls: Mutex::new(Vec::new()),
        queries: Mutex::new(Vec::new()),
    };
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), true);
    let body = post_body(&["o1", "o1", "missing"]);
    let (status, answer_body) =
        answer(info_post_response(Some(&store), &access, Some(&caller), &body).await).await;
    assert_eq!(status, 200);
    let rows = list(&answer_body);
    assert_eq!(rows.len(), 1);
    assert_eq!(text(field(&rows[0], "organization_id")), "o1");
    assert_calls(&store, &["post:[\"o1\", \"o1\", \"missing\"]"]);
}

#[tokio::test]
async fn missing_query_422() {
    let store = ScriptedStore::default();
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), false);
    let expected = json_object(
        r#"{"detail":[{"type":"missing","loc":["query","organization_id"],"msg":"Field required","input":null}]}"#,
    );
    let (status, body) =
        answer(info_get_response(Some(&store), &access, Some(&caller), None).await).await;
    assert_eq!(status, 422);
    assert_eq!(body, expected);
    let (missing_status, missing_body) =
        answer(info_get_response(Some(&store), &access, Some(&caller), Some("org_id=o1")).await)
            .await;
    assert_eq!(missing_status, 422);
    assert_eq!(missing_body, expected);
    assert_calls(&store, &[]);
    assert!(access.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_bearer() {
    let store = ScriptedStore::default();
    let access = ScriptedAccess::default();
    let expected = (500_u16, "Internal Server Error".to_owned());
    assert_eq!(
        text_answer(list_response(Some(&store), None, None).await).await,
        expected
    );
    assert_eq!(
        text_answer(
            info_get_response(Some(&store), &access, None, Some("organization_id=o1")).await
        )
        .await,
        expected
    );
    let body = post_body(&["o1"]);
    assert_eq!(
        text_answer(info_post_response(Some(&store), &access, None, &body).await).await,
        expected
    );
    assert_calls(&store, &[]);
    assert!(access.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::null_body("null", r#"{"detail":[{"type":"model_attributes_type","loc":["body"],"msg":"Input should be a valid dictionary or object to extract fields from","input":null}]}"#)]
#[case::list_body("[]", r#"{"detail":[{"type":"model_attributes_type","loc":["body"],"msg":"Input should be a valid dictionary or object to extract fields from","input":[]}]}"#)]
#[case::text_organizations(r#"{"organizations":"x"}"#, r#"{"detail":[{"type":"list_type","loc":["body","organizations"],"msg":"Input should be a valid list","input":"x"}]}"#)]
#[case::non_text_id(r#"{"organizations":[1]}"#, r#"{"detail":[{"type":"string_type","loc":["body","organizations",0],"msg":"Input should be a valid string","input":1}]}"#)]
#[case::missing_organizations("{}", r#"{"detail":[{"type":"missing","loc":["body","organizations"],"msg":"Field required","input":{}}]}"#)]
#[tokio::test]
async fn post_validation_422_shapes(#[case] body_json: &str, #[case] expected: &str) {
    let store = ScriptedStore::default();
    let access = ScriptedAccess::default();
    let caller = caller(Some("u1"), true);
    let body = json_object(body_json);
    let (status, answer_body) =
        answer(info_post_response(Some(&store), &access, Some(&caller), &body).await).await;
    assert_eq!(status, 422);
    assert_eq!(answer_body, json_object(expected));
    assert_calls(&store, &[]);
    assert!(access.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_json_422_shape() {
    let problem = RequestValidationError::InvalidJson {
        message: "expected value at line 1 column 1".to_owned(),
    };
    let (status, body) = answer(problem.into_response()).await;
    assert_eq!(status, 422);
    assert_eq!(
        body,
        json_object(
            r#"{"detail":[{"type":"json_invalid","loc":["body",0],"msg":"JSON decode error","input":{"error":"expected value at line 1 column 1"}}]}"#
        )
    );
}

#[tokio::test]
async fn missing_body_422_shape() {
    let (status, body) = answer(RequestValidationError::MissingBody.into_response()).await;
    assert_eq!(status, 422);
    assert_eq!(
        body,
        json_object(
            r#"{"detail":[{"type":"missing","loc":["body"],"msg":"Field required","input":null}]}"#
        )
    );
}

#[test]
fn redaction_leaves_members_without_a_user() {
    let mut row = organization_row(
        "o1",
        "acme",
        vec![membership("u1", "o1", None, None)],
        Vec::new(),
    );
    redact_member_passwords(&mut row);
    assert_eq!(row.members[0].user, None);
}

#[test]
fn redaction_keeps_user_objects_without_a_password() {
    let user = serde_json::from_str::<JsonData>(r#"{"user_id": "u2"}"#).expect("the member user");
    let mut row = organization_row(
        "o1",
        "acme",
        vec![membership("u2", "o1", None, Some(user))],
        Vec::new(),
    );
    redact_member_passwords(&mut row);
    let Some(JsonData::Object(kept)) = &row.members[0].user else {
        panic!("the member user");
    };
    assert!(!kept.contains_key("password"));
}
