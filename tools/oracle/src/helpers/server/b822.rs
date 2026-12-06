mod fakes;
mod input;

use std::collections::BTreeMap;
use std::sync::Arc;

use self::fakes::name_store;
use self::input::{AgentRow, Call, Caller, Database, GroupRow, Input, KeyRow, Route, TeamRow};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::access_group_read::names::DisplayNames;
use betterlite_server_management::access_group_read::protocols::records::{
    AccessGroupRecord, AgentRecord, KeyRecord, TeamRecord,
};
use betterlite_server_management::access_group_write::fixtures::database::FakeDatabase;
use betterlite_server_management::access_group_write::fixtures::snapshot::FakeSnapshot;
use betterlite_server_management::access_group_write::fixtures::state::FakeState;
use betterlite_server_management::access_group_write::http::{
    AccessGroupWriteState, GROUP_PATH, LIST_PATH, UNIFIED_GROUP_PATH, UNIFIED_LIST_PATH, routes,
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok(json!(answers))
        })
    }
}

// One write through the real management router, with the rows the call hands in and the tables it leaves
async fn answer(call: &Call) -> HelperResult {
    let fake = match &call.database {
        Some(rows) => Some(fake_database(rows)?),
        None => None,
    };
    let state = Arc::new(AccessGroupWriteState {
        database: fake.clone(),
        names: DisplayNames {
            store: name_store(call.database.as_ref()),
            registry: Arc::new(AgentRegistry::default()),
            config_servers: BTreeMap::new(),
        },
    });
    let response = routes(state)
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?
    };
    let snapshot = match &fake {
        Some(database) => database.snapshot(),
        None => FakeSnapshot::default(),
    };
    let tables = serde_json::to_value(snapshot).map_err(|error| failure(error.to_string()))?;
    Ok(json!({"status": status, "body": body, "tables": tables}))
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let (method, uri) = match call.route {
        Route::Create => {
            let path = if call.alias {
                UNIFIED_LIST_PATH
            } else {
                LIST_PATH
            };
            ("POST", path.to_owned())
        }
        Route::Update => ("PUT", member_uri(call, GROUP_PATH, UNIFIED_GROUP_PATH)?),
        Route::Delete => ("DELETE", member_uri(call, GROUP_PATH, UNIFIED_GROUP_PATH)?),
    };
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(auth_context(&call.caller)?);
    let request = match call.route {
        Route::Create | Route::Update => {
            let Some(value) = call.body.as_ref() else {
                return Err(failure(String::from(
                    "a create or update call names a body",
                )));
            };
            let bytes = serde_json::to_vec(value).map_err(|error| failure(error.to_string()))?;
            builder.body(Body::from(bytes))
        }
        Route::Delete => builder.body(Body::empty()),
    };
    request.map_err(|error| failure(error.to_string()))
}

fn member_uri(call: &Call, plain: &str, unified: &str) -> Result<String, Box<HelperError>> {
    let Some(access_group_id) = call.access_group_id.as_deref() else {
        return Err(failure(String::from(
            "a write call on one group names its id",
        )));
    };
    let template = if call.alias { unified } else { plain };
    Ok(template.replace("{access_group_id}", access_group_id))
}

fn fake_database(rows: &Database) -> Result<FakeDatabase, Box<HelperError>> {
    let mut groups = Vec::with_capacity(rows.groups.len());
    for row in &rows.groups {
        groups.push(group_record(row)?);
    }
    let mut teams = Vec::with_capacity(rows.teams.len());
    for row in &rows.teams {
        teams.push(team_record(row));
    }
    let mut keys = Vec::with_capacity(rows.keys.len());
    for row in &rows.keys {
        keys.push(key_record(row));
    }
    let mut agents = Vec::with_capacity(rows.agents.len());
    for row in &rows.agents {
        agents.push(agent_record(row));
    }
    Ok(FakeDatabase::new(FakeState {
        groups,
        teams,
        keys,
        agents,
    }))
}

fn group_record(row: &GroupRow) -> Result<AccessGroupRecord, Box<HelperError>> {
    let created_at = timestamp(&row.created_at)?;
    let updated_at = match row.updated_at.as_deref() {
        Some(text) => timestamp(text)?,
        None => created_at,
    };
    Ok(AccessGroupRecord {
        access_group_id: row.access_group_id.clone(),
        access_group_name: row.access_group_name.clone(),
        description: row.description.clone(),
        access_model_names: Some(row.access_model_names.clone()),
        access_mcp_server_ids: Some(row.access_mcp_server_ids.clone()),
        access_agent_ids: Some(row.access_agent_ids.clone()),
        assigned_team_ids: Some(row.assigned_team_ids.clone()),
        assigned_key_ids: Some(row.assigned_key_ids.clone()),
        created_at,
        created_by: row.created_by.clone(),
        updated_at,
        updated_by: row.updated_by.clone(),
    })
}

fn team_record(row: &TeamRow) -> TeamRecord {
    TeamRecord {
        team_id: row.team_id.clone(),
        team_alias: row.team_alias.clone(),
        access_group_ids: Some(row.access_group_ids.clone()),
    }
}

fn key_record(row: &KeyRow) -> KeyRecord {
    KeyRecord {
        token: row.token.clone(),
        access_group_ids: Some(row.access_group_ids.clone()),
    }
}

fn agent_record(row: &AgentRow) -> AgentRecord {
    AgentRecord {
        agent_id: row.agent_id.clone(),
        access_group_ids: Some(row.access_group_ids.clone()),
    }
}

fn timestamp(text: &str) -> Result<NaiveDateTime, Box<HelperError>> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .map_err(|error| failure(error.to_string()))
}

fn auth_context(caller: &Caller) -> Result<AuthContext, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    fields.insert(
        "user_id".to_owned(),
        JsonData::String(caller.user_id.clone()),
    );
    fields.insert(
        "user_role".to_owned(),
        JsonData::String(caller.user_role.clone()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| failure(error.to_string()))?;
    Ok(AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "oracle".to_owned(),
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
    })
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "Internal".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
