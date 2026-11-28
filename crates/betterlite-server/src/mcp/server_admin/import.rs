use std::collections::BTreeSet;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::connector_import::convert::{
    ConnectorConversionError, ConnectorOutcome, ConvertedConnector, convert_connector_entries,
};
use betterlite_mcp::connector_import::request::{
    ConnectorImportRequest, MCPConnectorImportFailure, MCPConnectorImportResponse,
    MCPConnectorImportResult, MCPConnectorImportSkipped,
};
use betterlite_mcp::server_payload::names::validate_and_normalize_payload;
use betterlite_mcp::server_payload::rules::identifier_conflict_message;
// the request body model validator runs before the handler, so this crate's Json is only the raw decode
use betterlite_prompts::arguments::json::Json as RequestJson;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::server_writes::CreatedServer;
use crate::search_tool_routes::body::decode_body;

use super::error::Issue;
use super::shared::{is_admin, require_database, touched_by};
use super::{AdminError, DATABASE_MESSAGE, IMPORT_SERVERS, ServerAdmin};

// One conversion after classification: either it is still to be created or it already has its answer
enum ClassifiedEntry {
    Converted(ConvertedConnector),
    Failed(ConnectorConversionError),
    Skipped { name: String, reason: String },
}

// The entry's final answer, one per input entry, in input order
enum ImportOutcome {
    Imported {
        name: String,
        server_id: String,
        alias: String,
    },
    Skipped {
        name: String,
        reason: String,
    },
    Failed(ConnectorConversionError),
}

// POST /v1/mcp/server/import: the body parses first (FastAPI's 422), then B865 wraps every step below
pub(super) async fn import_mcp_servers(
    State(state): State<ServerAdmin>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<(StatusCode, Json<MCPConnectorImportResponse>), AdminError> {
    let value = decode_body::<RequestJson>(&body)?;
    // B4716 parses the connector body itself; a body it cannot turn into entries is FastAPI's 422
    let request = ConnectorImportRequest::from_slice(&body)
        .map_err(|error| import_body_error(&value, &error))?;
    let routes = &state;
    let response = state
        .manage(caller, IMPORT_SERVERS, move |auth| async move {
            run_import(routes, &auth, request).await
        })
        .await?;
    Ok((StatusCode::OK, Json(response)))
}

fn import_body_error(value: &RequestJson, error: &serde_json::Error) -> AdminError {
    let object = value.as_object();
    let present = object.is_some_and(|fields| {
        fields.contains_key("mcp_servers") || fields.contains_key("mcpServers")
    });
    let (kind, msg) = if present {
        ("value_error", error.to_string())
    } else {
        ("missing", String::from("Field required"))
    };
    let loc = if object.is_some() {
        vec![String::from("body"), String::from("mcp_servers")]
    } else {
        vec![String::from("body")]
    };
    AdminError::InvalidBody {
        issues: vec![Issue { kind, loc, msg }],
    }
}

async fn run_import(
    state: &ServerAdmin,
    auth: &UserAPIKeyAuth,
    request: ConnectorImportRequest,
) -> Result<MCPConnectorImportResponse, AdminError> {
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    if !is_admin(auth) {
        return Err(AdminError::ImportForbidden);
    }
    let conversions = convert_connector_entries(&request, &state.rules.stdio);
    let existing = existing_names(state).await?;
    let classified = classify(conversions, &existing);
    let outcomes = create_entries(state, &touched_by(auth), classified).await;
    let reload = outcomes
        .iter()
        .any(|outcome| matches!(outcome, ImportOutcome::Imported { .. }));
    if reload {
        reload_registry(state).await;
    }
    Ok(assemble(outcomes))
}

// The names a new entry may not take: every stored alias and server_name, lowercased, drafts left out
async fn existing_names(state: &ServerAdmin) -> Result<BTreeSet<String>, AdminError> {
    let rows = state
        .store
        .get_all_servers()
        .await
        .map_err(AdminError::Lookup)?;
    let mut names = BTreeSet::new();
    for row in rows {
        for value in [row.alias.as_deref(), row.server_name.as_deref()] {
            if let Some(text) = value.filter(|text| !text.is_empty()) {
                names.insert(text.to_lowercase());
            }
        }
    }
    Ok(names)
}

fn classify(
    conversions: Vec<ConnectorOutcome>,
    existing: &BTreeSet<String>,
) -> Vec<ClassifiedEntry> {
    let aliases: Vec<Option<String>> = conversions.iter().map(conversion_alias).collect();
    conversions
        .into_iter()
        .enumerate()
        .map(|(index, outcome)| {
            classify_one(outcome, aliases.get(..index).unwrap_or_default(), existing)
        })
        .collect()
}

fn conversion_alias(outcome: &ConnectorOutcome) -> Option<String> {
    match outcome {
        ConnectorOutcome::Converted(converted) => converted.request.alias.clone(),
        ConnectorOutcome::Failed(_) => None,
    }
}

// The existing names are tested first; the duplicate test uses every earlier conversion, skipped or not
fn classify_one(
    outcome: ConnectorOutcome,
    earlier: &[Option<String>],
    existing: &BTreeSet<String>,
) -> ClassifiedEntry {
    let converted = match outcome {
        ConnectorOutcome::Failed(error) => return ClassifiedEntry::Failed(error),
        ConnectorOutcome::Converted(converted) => converted,
    };
    let alias = converted.request.alias.clone().unwrap_or_default();
    let lowered = alias.to_lowercase();
    if existing.contains(&lowered) {
        return ClassifiedEntry::Skipped {
            name: converted.name,
            reason: format!("An MCP server named '{alias}' already exists."),
        };
    }
    if earlier
        .iter()
        .flatten()
        .any(|value| value.to_lowercase() == lowered)
    {
        return ClassifiedEntry::Skipped {
            name: converted.name,
            reason: format!("Duplicate connector name '{alias}' in the import payload."),
        };
    }
    ClassifiedEntry::Converted(converted)
}

// One entry at a time in input order, so a later entry is written after an earlier one's row exists
async fn create_entries(
    state: &ServerAdmin,
    touched_by: &str,
    entries: Vec<ClassifiedEntry>,
) -> Vec<ImportOutcome> {
    let mut outcomes = Vec::with_capacity(entries.len());
    for entry in entries {
        let outcome = match entry {
            ClassifiedEntry::Converted(converted) => {
                create_one(state, touched_by, &converted).await
            }
            ClassifiedEntry::Failed(error) => ImportOutcome::Failed(error),
            ClassifiedEntry::Skipped { name, reason } => ImportOutcome::Skipped { name, reason },
        };
        outcomes.push(outcome);
    }
    outcomes
}

async fn create_one(
    state: &ServerAdmin,
    touched_by: &str,
    converted: &ConvertedConnector,
) -> ImportOutcome {
    let name = converted.name.clone();
    let mut request = converted.request.clone();
    if let Err(error) = validate_and_normalize_payload(request.as_mut(), &state.rules) {
        return ImportOutcome::Failed(ConnectorConversionError {
            name,
            error: error.to_string(),
        });
    }
    match state.store.create(request.as_ref(), touched_by).await {
        Ok(CreatedServer::Created(server)) => imported(state, name, &server).await,
        Ok(CreatedServer::Conflict(conflict)) => ImportOutcome::Skipped {
            name,
            reason: identifier_conflict_message(&conflict),
        },
        Err(error) => {
            tracing::error!("Error importing mcp server {name}: {error}");
            let message = error.to_string();
            ImportOutcome::Failed(ConnectorConversionError {
                name,
                error: message,
            })
        }
    }
}

async fn imported(state: &ServerAdmin, name: String, server: &McpServerTable) -> ImportOutcome {
    if let Err(error) = state.mutator.add(server).await {
        tracing::error!(
            "Imported mcp server {name} committed but in-memory registration failed: {error}"
        );
    }
    ImportOutcome::Imported {
        name,
        server_id: server.server_id.clone(),
        alias: server.alias.clone().unwrap_or_default(),
    }
}

// One reload for the whole import, and only when an entry was committed; its error never changes the response
async fn reload_registry(state: &ServerAdmin) {
    if let Err(error) = state.mutator.reload().await {
        tracing::error!("MCP connector import committed but registry refresh failed: {error}");
    }
}

// The three lists in input order; a conversion failure and a create failure share the errors list
fn assemble(outcomes: Vec<ImportOutcome>) -> MCPConnectorImportResponse {
    let mut response = MCPConnectorImportResponse {
        imported: Vec::new(),
        skipped: Vec::new(),
        errors: Vec::new(),
    };
    for outcome in outcomes {
        match outcome {
            ImportOutcome::Imported {
                name,
                server_id,
                alias,
            } => response.imported.push(MCPConnectorImportResult {
                name,
                server_id,
                alias,
            }),
            ImportOutcome::Skipped { name, reason } => {
                response
                    .skipped
                    .push(MCPConnectorImportSkipped { name, reason });
            }
            ImportOutcome::Failed(error) => response.errors.push(MCPConnectorImportFailure {
                name: error.name,
                error: error.error,
            }),
        }
    }
    response
}

mod tests;
