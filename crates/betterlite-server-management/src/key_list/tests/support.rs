use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, TimeZone as _, Utc};

use crate::key_list::aliases::{AliasStore, AliasStoreError};
use crate::key_list::error::ScopeFailure;
use crate::key_list::query::{KeyListParams, parse_key_list_query};
use crate::key_list::scope::{AliasScope, AliasScopeSql, KeyListScope, ScopeSelectors};
use crate::key_query_plan::KeyQueryPlanError;
use crate::key_query_plan::filters::{KeyColumn, KeyScalar, Where};
use crate::key_query_plan::plan::KeyQueryPlan;
use crate::key_query_plan::response::{KeyListEntry, KeyRow};
use crate::key_query_plan::sort::SortError;
use crate::key_query_plan::source::KeyListSource;
use crate::key_query_plan::sql::{RenderedQuery, SqlValue};

// a stable clock so the status and expires clauses a case builds cannot move between runs
pub(super) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

fn caller(user_id: Option<&str>, role: Option<UserRole>) -> TeamCaller {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(id) = user_id {
        fields.insert(String::from("user_id"), JsonData::String(id.to_owned()));
    }
    if let Some(role) = role {
        fields.insert(
            String::from("user_role"),
            JsonData::String(role.to_string()),
        );
    }
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    TeamCaller::try_from(&auth).unwrap()
}

pub(super) fn admin() -> TeamCaller {
    caller(Some("admin-user"), Some(UserRole::ProxyAdmin))
}

pub(super) fn internal(user_id: &str) -> TeamCaller {
    caller(Some(user_id), Some(UserRole::InternalUser))
}

pub(super) fn defaults() -> KeyListParams {
    parse_key_list_query("").unwrap()
}

pub(super) fn equals(column: KeyColumn, text: &str) -> Where {
    Where::Equals(column, KeyScalar::Text(String::from(text)))
}

pub(super) fn substring(column: KeyColumn, text: &str) -> Where {
    Where::ContainsInsensitive(column, String::from(text))
}

// every leaf predicate of a clause tree, with the And/Or nodes that only group them dropped
fn leaves(clause: &[Where]) -> Vec<&Where> {
    let mut found: Vec<&Where> = Vec::new();
    let mut pending: Vec<&Where> = clause.iter().collect();
    while let Some(entry) = pending.pop() {
        match entry {
            Where::And(children) | Where::Or(children) => pending.extend(children.iter().flatten()),
            Where::IsNull(_)
            | Where::IsNotNull(_)
            | Where::Equals(_, _)
            | Where::NotEquals(_, _)
            | Where::Before(_, _)
            | Where::AtOrAfter(_, _)
            | Where::ContainsInsensitive(_, _)
            | Where::In(_, _)
            | Where::HasSome(_, _) => found.push(entry),
        }
    }
    found
}

pub(super) fn holds(clause: &[Where], needle: &Where) -> bool {
    leaves(clause).into_iter().any(|entry| entry == needle)
}

pub(super) fn names_column(clause: &[Where], column: KeyColumn) -> bool {
    leaves(clause)
        .into_iter()
        .filter_map(column_of_leaf)
        .any(|found| found == column)
}

// the column a leaf predicate compares, or none for a group node leaves never returns
fn column_of_leaf(entry: &Where) -> Option<KeyColumn> {
    match entry {
        Where::IsNull(found) | Where::IsNotNull(found) => Some(*found),
        Where::Equals(found, _)
        | Where::NotEquals(found, _)
        | Where::Before(found, _)
        | Where::AtOrAfter(found, _)
        | Where::ContainsInsensitive(found, _)
        | Where::In(found, _)
        | Where::HasSome(found, _) => Some(*found),
        Where::And(_) | Where::Or(_) => None,
    }
}

fn denial() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("You are not authorized to check this team's keys"),
        error_type: ProxyErrorTypes::BadRequestError.to_string(),
        param: Some(String::from("team_id")),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[derive(Clone, Copy)]
pub(super) enum ScopeFault {
    Denied,
    Forbidden,
    Read,
}

#[derive(Default)]
pub(super) struct FakeScope {
    pub(super) fault: Option<ScopeFault>,
    pub(super) user: bool,
    pub(super) teams: Vec<String>,
    pub(super) member: Vec<String>,
    pub(super) admin: Vec<String>,
    pub(super) permitted: Vec<String>,
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) selectors: Mutex<Vec<Vec<Option<String>>>>,
}

impl FakeScope {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn selector_values(&self) -> Vec<Vec<Option<String>>> {
        self.selectors.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyListScope for FakeScope {
    type User = u32;
    type Team = String;

    async fn validate(&self, selectors: &ScopeSelectors<'_>) -> Result<Option<u32>, ScopeFailure> {
        self.calls.lock().unwrap().push(String::from("validate"));
        let captured = vec![
            selectors.user_id.map(str::to_owned),
            selectors.team_id.map(str::to_owned),
            selectors.organization_id.map(str::to_owned),
            selectors.key_alias.map(str::to_owned),
            selectors.key_hash.map(str::to_owned),
        ];
        self.selectors.lock().unwrap().push(captured);
        match self.fault {
            Some(ScopeFault::Denied) => Err(ScopeFailure::Proxy(Box::new(denial()))),
            Some(ScopeFault::Forbidden) => Err(ScopeFailure::Forbidden(String::from(
                "You are not allowed to access this key's info. Your role=internal_user",
            ))),
            Some(ScopeFault::Read) => Err(ScopeFailure::Read(String::from(
                "the caller's user row could not be read",
            ))),
            None => Ok(self.user.then_some(1_u32)),
        }
    }

    async fn team_objects(&self, _user: Option<&u32>) -> Result<Vec<String>, ScopeFailure> {
        self.calls.lock().unwrap().push(String::from("teams"));
        Ok(self.teams.clone())
    }

    fn member_team_ids(&self, _teams: &[String]) -> Vec<String> {
        self.member.clone()
    }

    fn admin_team_ids(&self, _teams: &[String]) -> Vec<String> {
        self.admin.clone()
    }

    fn list_permission_team_ids(&self, _teams: &[String]) -> Vec<String> {
        self.permitted.clone()
    }
}

#[derive(Clone, Copy)]
pub(super) enum SourceFault {
    Sort,
    Database,
}

#[derive(Default)]
pub(super) struct FakeSource {
    pub(super) total: i64,
    pub(super) page_fault: Option<SourceFault>,
    pub(super) count_fault: Option<SourceFault>,
    pub(super) plans: Mutex<Vec<KeyQueryPlan>>,
    pub(super) rows: Vec<KeyRow>,
}

impl FakeSource {
    pub(super) fn plans(&self) -> Vec<KeyQueryPlan> {
        self.plans.lock().unwrap().clone()
    }
}

fn source_failure(fault: SourceFault) -> KeyQueryPlanError {
    match fault {
        SourceFault::Sort => KeyQueryPlanError::Sort(SortError::Order),
        SourceFault::Database => KeyQueryPlanError::Database(DbError::NoDbConnected),
    }
}

impl KeyListSource for FakeSource {
    fn fetch_page(
        &self,
        plan: &KeyQueryPlan,
    ) -> impl Future<Output = Result<Vec<KeyRow>, KeyQueryPlanError>> + Send {
        self.plans.lock().unwrap().push(plan.clone());
        let fault = self.page_fault;
        let rows = self.rows.clone();
        async move { fault.map_or(Ok(rows), |found| Err(source_failure(found))) }
    }

    fn count(
        &self,
        _plan: &KeyQueryPlan,
    ) -> impl Future<Output = Result<i64, KeyQueryPlanError>> + Send {
        let fault = self.count_fault;
        let total = self.total;
        async move { fault.map_or(Ok(total), |found| Err(source_failure(found))) }
    }

    fn find_users(
        &self,
        ids: Vec<String>,
    ) -> impl Future<Output = Result<Vec<LiteLLMUserTable>, KeyQueryPlanError>> + Send {
        async move {
            Ok(ids
                .iter()
                .map(|user_id| user_row(user_id.as_str()))
                .collect())
        }
    }

    fn attach_object_permission(
        &self,
        _row: &mut KeyRow,
    ) -> impl Future<Output = Result<(), KeyQueryPlanError>> + Send {
        async move { Ok(()) }
    }
}

pub(super) fn only_plan(source: &FakeSource) -> KeyQueryPlan {
    let plans = source.plans();
    assert_eq!(plans.len(), 1);
    plans[0].clone()
}

// one live key row as the store hands it over, before expansion adds the owner object
pub(super) fn key_row(user_id: &str) -> KeyRow {
    let mut row = BTreeMap::new();
    row.insert(
        String::from("token"),
        JsonData::String(String::from("hash-1")),
    );
    row.insert(
        String::from("user_id"),
        JsonData::String(String::from(user_id)),
    );
    row
}

// the wire fields of a response entry, so an expansion hidden in the flattened auth is visible
pub(super) fn entry_fields(entry: &KeyListEntry) -> BTreeMap<String, JsonData> {
    let document = serde_json::to_string(entry).unwrap();
    let value: JsonData = serde_json::from_str(&document).unwrap();
    let JsonData::Object(fields) = value else {
        panic!("a full key entry serializes to an object");
    };
    fields
}

// the user row a key's owner reads as; only user_id is required, every other column defaults
fn user_row(user_id: &str) -> LiteLLMUserTable {
    serde_json::from_str(&format!(r#"{{"user_id":"{user_id}"}}"#)).unwrap()
}

#[derive(Default)]
pub(super) struct FakeAliasStore {
    pub(super) total: Option<i64>,
    pub(super) rows: Vec<String>,
    pub(super) fail: bool,
    pub(super) count_queries: Mutex<Vec<RenderedQuery>>,
    pub(super) page_queries: Mutex<Vec<RenderedQuery>>,
}

impl FakeAliasStore {
    pub(super) fn count_queries(&self) -> Vec<RenderedQuery> {
        self.count_queries.lock().unwrap().clone()
    }

    pub(super) fn page_queries(&self) -> Vec<RenderedQuery> {
        self.page_queries.lock().unwrap().clone()
    }
}

#[async_trait]
impl AliasStore for FakeAliasStore {
    async fn count(&self, query: &RenderedQuery) -> Result<Option<i64>, AliasStoreError> {
        self.count_queries.lock().unwrap().push(query.clone());
        match self.fail {
            true => Err(AliasStoreError::Database(DbError::NoDbConnected)),
            false => Ok(self.total),
        }
    }

    async fn aliases(&self, query: &RenderedQuery) -> Result<Vec<String>, AliasStoreError> {
        self.page_queries.lock().unwrap().push(query.clone());
        match self.fail {
            true => Err(AliasStoreError::Database(DbError::NoDbConnected)),
            false => Ok(self.rows.clone()),
        }
    }
}

pub(super) fn only_count_query(store: &FakeAliasStore) -> RenderedQuery {
    let queries = store.count_queries();
    assert_eq!(queries.len(), 1);
    queries[0].clone()
}

pub(super) fn only_page_query(store: &FakeAliasStore) -> RenderedQuery {
    let queries = store.page_queries();
    assert_eq!(queries.len(), 1);
    queries[0].clone()
}

#[derive(Default)]
pub(super) struct FakeAliasScope {
    pub(super) params: Vec<String>,
    pub(super) where_parts: Vec<String>,
    pub(super) fail: bool,
    pub(super) calls: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl AliasScope for FakeAliasScope {
    async fn alias_scope(&self, bound_before: &[String]) -> Result<AliasScopeSql, ScopeFailure> {
        self.calls.lock().unwrap().push(bound_before.to_vec());
        if self.fail {
            return Err(ScopeFailure::Read(String::from(
                "the caller's user row could not be read",
            )));
        }
        Ok(AliasScopeSql {
            params: self.params.clone(),
            where_parts: self.where_parts.clone(),
        })
    }
}

pub(super) fn text(value: &str) -> SqlValue {
    SqlValue::Text(String::from(value))
}
