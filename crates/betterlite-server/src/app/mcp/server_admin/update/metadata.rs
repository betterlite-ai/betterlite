use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_db::mcp_stored_contracts::MAX_STORED_BYTES;
use betterlite_mcp::server_payload::names::validate_and_normalize_payload;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_prompts::arguments::json::Json;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::BodyError;

use super::UpdateError;

pub(super) struct Preflight {
    pub(super) checks: Vec<u8>,
    pub(super) payload: Box<UpdateMCPServerRequest>,
}

// MCPInfo applies a stored-record limit per encoded value, even during request deserialization.
pub(super) fn preflight(value: Json) -> Result<Option<Vec<u8>>, UpdateError> {
    let Json::Object(mut fields) = value else {
        return Ok(None);
    };
    let Some(Json::Object(metadata)) = fields.shift_remove("mcp_info") else {
        return Ok(None);
    };
    for entry in metadata.values() {
        let encoded = serde_json::to_vec(entry).map_err(UpdateError::Encoding)?;
        if encoded.len() > MAX_STORED_BYTES {
            return serde_json::to_vec(&fields)
                .map(Some)
                .map_err(UpdateError::Encoding);
        }
    }
    Ok(None)
}

impl Preflight {
    pub(super) fn into_body(
        mut self,
        caller: Option<&AuthContext>,
        rules: &PayloadRules,
        has_database: bool,
    ) -> Result<Vec<u8>, BodyError> {
        // B4721 rejects these requests before any write. Let it produce its database, name or role error.
        let role = caller
            .and_then(|context| context.principal.source_key.0.as_ref())
            .and_then(|key| key_identity(key).user_role);
        if !has_database
            || role != Some(UserRole::ProxyAdmin)
            || validate_and_normalize_payload(self.payload.as_mut(), rules).is_err()
        {
            return Ok(self.checks);
        }
        // Never allow a partial update to persist without its metadata.
        Err(BodyError::value_error(
            &["body", "mcp_info"],
            "MCP metadata exceeds the storage limit".to_owned(),
        ))
    }
}
