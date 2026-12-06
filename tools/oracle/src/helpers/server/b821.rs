mod fakes;
mod input;

use std::collections::BTreeMap;
use std::sync::Arc;

use self::fakes::{FakeDatabase, FakeNameStore};
use self::input::{Call, Caller, Database, GroupRow, Input, Route, TeamRow};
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
use betterlite_server_management::access_group_read::http::{
    AccessGroupReadState, GET_PATH, LIST_PATH, UNIFIED_GET_PATH, UNIFIED_LIST_PATH, routes,
};
use betterlite_server_management::access_group_read::names::DisplayNames;
use betterlite_server_management::access_group_read::protocols::records::{
    AccessGroupRecord, TeamRecord,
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

// One GET through the real management router, answered the way both servers answer it
async fn answer(call: &Call) -> HelperResult {
    let database = match &call.database {
        Some(rows) => Some(fake_database(rows)?),
        None => None,
    };
    let state = Arc::new(AccessGroupReadState {
        database,
        names: DisplayNames {
            store: name_store(call.database.as_ref()),
            registry: Arc::new(AgentRegistry::default()),
            config_servers: BTreeMap::new(),
        },
    });
    let request = Request::builder()
        .method("GET")
        .uri(uri(call)?)
        .extension(auth_context(&call.caller)?)
        .body(Body::empty())
        .map_err(|error| failure(error.to_string()))?;
    let response = routes(state)
        .oneshot(request)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    Ok(json!({"status": status, "body": body}))
}

fn uri(call: &Call) -> Result<String, Box<HelperError>> {
    let path = match call.route {
        Route::List => {
            if call.alias {
                UNIFIED_LIST_PATH
            } else {
                LIST_PATH
            }
        }
        Route::Get => {
            let Some(group_id) = call.access_group_id.as_deref() else {
                return Err(failure(String::from("a get call names an access group id")));
            };
            let template = if call.alias {
                UNIFIED_GET_PATH
            } else {
                GET_PATH
            };
            return Ok(template.replace("{access_group_id}", group_id));
        }
    };
    Ok(path.to_owned())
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
    Ok(FakeDatabase { groups, teams })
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

fn timestamp(text: &str) -> Result<NaiveDateTime, Box<HelperError>> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .map_err(|error| failure(error.to_string()))
}

// LiteLLM's row rules: an MCP alias falls back to its server name, an empty key alias names nothing
fn name_store(rows: Option<&Database>) -> FakeNameStore {
    let mut names = FakeNameStore::default();
    let Some(given) = rows else {
        return names;
    };
    for row in &given.mcp_servers {
        let alias = row.alias.as_deref().filter(|text| !text.is_empty());
        let server_name = row.server_name.as_deref().filter(|text| !text.is_empty());
        let label = alias.or(server_name);
        if let Some(text) = label {
            names.mcp.insert(row.server_id.clone(), text.to_owned());
        }
    }
    for row in &given.agents {
        names
            .agents
            .insert(row.agent_id.clone(), row.agent_name.clone());
    }
    for row in &given.keys {
        let Some(alias) = row.key_alias.as_deref() else {
            continue;
        };
        if !alias.is_empty() {
            names.keys.insert(row.token.clone(), alias.to_owned());
        }
    }
    names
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
