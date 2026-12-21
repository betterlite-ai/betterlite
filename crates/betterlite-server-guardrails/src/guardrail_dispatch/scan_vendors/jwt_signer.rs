use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::mcp_guardrail_translation::mapping_registration::McpCallType;
use betterlite_guardrails::mcp_jwt_signer::JwtSigner;
use betterlite_guardrails::mcp_jwt_signer::sign_request::{
    HookData, PreCallInput, SignError, sign,
};
use betterlite_guardrails::mcp_token_claims::{AuthFields, Claims};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::{PRE_CALL_ONLY, object_text};
use crate::guardrails::callback_caps::traits::HookOverrides;

#[derive(Default, Deserialize)]
#[serde(default)]
struct AuthWire {
    user_id: Option<String>,
    user_email: Option<String>,
    end_user_id: Option<String>,
    team_id: Option<String>,
    org_id: Option<String>,
    token: Option<SecretString>,
    api_key: Option<SecretString>,
    jwt_claims: Option<Claims>,
}

struct JwtSignerHook {
    signer: Arc<JwtSigner>,
}
fn sign_failure(error: SignError) -> GuardrailFailure {
    let status = error.status_code().as_u16();
    let detail = error.detail();
    let detail = IndexMap::from([("error".to_owned(), GuardrailValue::Text(detail.error))]);
    GuardrailFailure::HttpObject { status, detail }
}
pub(super) fn extra_headers(data: &Object) -> Option<BTreeMap<String, String>> {
    let Some(GuardrailValue::Object(headers)) = data.get("extra_headers") else {
        return None;
    };
    let mut converted = BTreeMap::new();
    for (name, value) in headers {
        if let GuardrailValue::Text(text) = value {
            converted.insert(name.clone(), text.clone());
        }
    }
    Some(converted)
}
pub(super) fn unix_now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}
pub(super) fn write_back(data: &mut Object, signed: HookData) {
    if let Some(name) = signed.tool_name {
        data.insert("mcp_tool_name".to_owned(), GuardrailValue::Text(name));
    }
    if let Some(headers) = signed.extra_headers {
        let converted = headers
            .into_iter()
            .map(|(name, value)| (name, GuardrailValue::Text(value)))
            .collect();
        data.insert(
            "extra_headers".to_owned(),
            GuardrailValue::Object(converted),
        );
    }
}
impl JwtSignerHook {
    async fn sign_with(
        &self,
        key: &UserAPIKeyAuth,
        data: &Object,
        call_type: McpCallType,
    ) -> Result<HookData, GuardrailFailure> {
        let bearer = object_text(data, "incoming_bearer_token")
            .filter(|text| !text.is_empty())
            .map(SecretString::from);
        let hook_data = HookData {
            tool_name: match call_type {
                McpCallType::ListMcpTools => None,
                McpCallType::CallMcpTool => object_text(data, "mcp_tool_name"),
            },
            incoming_bearer_token: bearer,
            extra_headers: extra_headers(data),
        };
        let encoded = SecretString::from(
            serde_json::to_string(key)
                .map_err(|error| GuardrailFailure::Other(error.to_string()))?,
        );
        let wire: AuthWire = serde_json::from_str(encoded.expose_secret())
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        let auth = AuthFields {
            user_id: wire.user_id,
            user_email: wire.user_email,
            end_user_id: wire.end_user_id,
            team_id: wire.team_id,
            org_id: wire.org_id,
            token: wire.token,
            api_key: wire.api_key,
        };
        let input = PreCallInput {
            auth: &auth,
            jwt_claims: wire.jwt_claims.as_ref(),
            data: &hook_data,
            call_type: Some(call_type),
            now: unix_now(),
        };
        sign(&self.signer, &input).await.map_err(sign_failure)
    }
}
impl VendorHook for JwtSignerHook {
    fn class_name(&self) -> &'static str {
        "MCPJWTSigner"
    }

    fn overrides(&self) -> HookOverrides {
        PRE_CALL_ONLY
    }

    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            let mcp_call_type = match call_type {
                "call_mcp_tool" => McpCallType::CallMcpTool,
                "list_mcp_tools" => McpCallType::ListMcpTools,
                _other => return Ok(PreCallOutcome::Unchanged),
            };
            if mcp_call_type == McpCallType::ListMcpTools {
                if !data.contains_key("extra_headers") {
                    return Ok(PreCallOutcome::Unchanged);
                }
                data.insert(
                    "mcp_tool_name".to_owned(),
                    GuardrailValue::Text(String::new()),
                );
            }
            let signed = self.sign_with(key, data, mcp_call_type).await?;
            write_back(data, signed);
            Ok(PreCallOutcome::Data(data.clone()))
        })
    }
}

pub(super) fn build(
    _ports: &ClassPorts,
    signer: &Arc<JwtSigner>,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Ok(LiveGuardrail::Vendor(Box::new(JwtSignerHook {
        signer: Arc::clone(signer),
    })))
}
