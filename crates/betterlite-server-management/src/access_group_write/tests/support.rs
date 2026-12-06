#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::response::Response;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;
use tower::ServiceExt as _;

use crate::access_group_read::names::DisplayNames;
use crate::access_group_write::fixtures::database::FakeDatabase;
use crate::access_group_write::http::{AccessGroupWriteState, routes};
use crate::management_display_names::{DisplayNameError, DisplayNameStore};

// The one display-name batch a fake is told to fail; a single field keeps clippy's bool limit off the fakes
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NameFailure {
    #[default]
    None,
    Mcp,
    Agents,
    Keys,
}

#[derive(Clone, Default)]
pub(crate) struct NameStore {
    pub(crate) mcp: BTreeMap<String, String>,
    pub(crate) agents: BTreeMap<String, String>,
    pub(crate) keys: BTreeMap<String, String>,
    pub(crate) failure: NameFailure,
}

// Every batch answers from its own map; only the category differs
macro_rules! name_batch {
    ($method:ident, $field:ident, $fail:ident) => {
        fn $method(
            &self,
            ids: BTreeSet<String>,
        ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send {
            if self.failure == NameFailure::$fail {
                return ready(Err(DisplayNameError::Database(DbError::NoDbConnected)));
            }
            ready(Ok(ids
                .iter()
                .filter_map(|id| self.$field.get(id).map(|name| (id.clone(), name.clone())))
                .collect()))
        }
    };
}

impl DisplayNameStore for NameStore {
    name_batch!(mcp_server_names, mcp, Mcp);
    name_batch!(agent_names, agents, Agents);
    name_batch!(key_names, keys, Keys);
}

pub(crate) fn display_names(store: NameStore) -> DisplayNames<NameStore> {
    DisplayNames {
        store,
        registry: Arc::new(AgentRegistry::default()),
        config_servers: BTreeMap::new(),
    }
}

pub(crate) fn admin() -> AuthContext {
    caller("proxy_admin")
}

pub(crate) fn member() -> AuthContext {
    caller("user")
}

fn caller(user_role: &str) -> AuthContext {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String("caller".to_owned()));
    fields.insert(
        "user_role".to_owned(),
        JsonData::String(user_role.to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller key builds");
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "caller".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

pub(crate) type WriteState = Arc<AccessGroupWriteState<FakeDatabase, DisplayNames<NameStore>>>;

pub(crate) fn write_state(database: Option<FakeDatabase>, names: NameStore) -> WriteState {
    Arc::new(AccessGroupWriteState {
        database,
        names: display_names(names),
    })
}

pub(crate) async fn call(
    state: WriteState,
    method: &str,
    uri: &str,
    context: Option<&AuthContext>,
    body: &str,
) -> (u16, Json) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(context) = context {
        builder = builder.extension(context.clone());
    }
    let request = builder
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    let response = routes(state)
        .oneshot(request)
        .await
        .expect("the router answers");
    response_parts(response).await
}

pub(crate) async fn response_parts(response: Response) -> (u16, Json) {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    if bytes.is_empty() {
        return (status, Json::Null);
    }
    match serde_json::from_slice(&bytes) {
        Ok(body) => (status, body),
        Err(_) => (
            status,
            Json::Text(String::from_utf8(bytes.to_vec()).expect("the plain body is UTF-8")),
        ),
    }
}

pub(crate) fn snapshot(database: &FakeDatabase) -> Json {
    let serialized = serde_json::to_string(&database.snapshot()).expect("the snapshot serializes");
    serde_json::from_str(&serialized).expect("the snapshot reads back")
}

pub(crate) fn fixture(text: &str) -> Json {
    serde_json::from_str(text).expect("the expected body parses")
}

pub(crate) fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    match value {
        Json::Object(fields) => fields
            .get(name)
            .unwrap_or_else(|| panic!("the body has no {name} field")),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("the body is not an object")
        }
    }
}

pub(crate) fn items(value: &Json) -> &[Json] {
    match value {
        Json::List(rows) => rows,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
            panic!("the body is not a list")
        }
    }
}

pub(crate) fn text_of(value: &Json) -> &str {
    match value {
        Json::Text(text) => text,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("the value is not text")
        }
    }
}

pub(crate) fn texts(value: &Json) -> Vec<&str> {
    items(value).iter().map(text_of).collect()
}

fn find_row<'row>(rows: &'row [Json], key: &str, id: &str) -> &'row Json {
    rows.iter()
        .find(|row| text_of(field(row, key)) == id)
        .unwrap_or_else(|| panic!("the snapshot has no row {id}"))
}

pub(crate) fn group_row<'row>(snapshot: &'row Json, access_group_id: &str) -> &'row Json {
    find_row(
        items(field(snapshot, "groups")),
        "access_group_id",
        access_group_id,
    )
}

pub(crate) fn team_row<'row>(snapshot: &'row Json, team_id: &str) -> &'row Json {
    find_row(items(field(snapshot, "teams")), "team_id", team_id)
}

pub(crate) fn key_row<'row>(snapshot: &'row Json, token: &str) -> &'row Json {
    find_row(items(field(snapshot, "keys")), "token", token)
}

pub(crate) fn agent_row<'row>(snapshot: &'row Json, agent_id: &str) -> &'row Json {
    find_row(items(field(snapshot, "agents")), "agent_id", agent_id)
}
