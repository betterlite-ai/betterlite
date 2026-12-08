use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_regenerate::flow::regenerate_key;
use betterlite_server_management::key_regenerate::ports::{
    EarlyDeps, GrantContext, MasterKeyRotation, ResourceGrants,
};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    role: Option<String>,
    api_key: Option<String>,
    user_id: Option<String>,
}

// One regenerate_key_fn call as the pre-license guards see it: the caller, the target and the raw body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    caller: Caller,
    key: Option<String>,
    data: Option<BTreeMap<String, JsonData>>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let value = runtime.block_on(scenario(input))?;
        Ok(value)
    }
}

async fn scenario(input: &Input) -> Result<Value, Box<HelperError>> {
    let auth = caller(input)?;
    let create_caller = CreateCaller::from_auth(&auth).or_value_error()?;
    let principal = principal(input)?;
    let mut data = match &input.data {
        Some(fields) => Some(
            RegenerateKeyRequest::read(&TypedValue {
                json: JsonData::Object(fields.clone()),
            })
            .or_value_error()?,
        ),
        None => None,
    };
    let early = EarlyDeps {
        caller: &create_caller,
        principal: &principal,
        master: &NoMasterRotation,
        master_key: None,
        has_database: false,
    };
    let outcome =
        regenerate_key::<NoResourceGrants>(&early, None, input.key.as_deref(), data.as_mut()).await;
    Ok(match outcome {
        Ok(_response) => view(None, None, None),
        Err(CaughtFailure::Http { status, .. }) => view(
            Some("internal_server_error"),
            None,
            Some(&status.to_string()),
        ),
        Err(CaughtFailure::Proxy(proxy)) => view(
            Some(&proxy.error_type),
            proxy.param.as_deref(),
            Some(&proxy.code),
        ),
        Err(CaughtFailure::Failure { .. }) => {
            view(Some("internal_server_error"), None, Some("500"))
        }
    })
}

// The caller LiteLLM receives: user_role, api_key and user_id, as the auth middleware resolved them.
fn caller(input: &Input) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(role) = &input.caller.role {
        fields.insert(String::from("user_role"), JsonData::String(role.clone()));
    }
    if let Some(api_key) = &input.caller.api_key {
        fields.insert(String::from("api_key"), JsonData::String(api_key.clone()));
    }
    if let Some(user_id) = &input.caller.user_id {
        fields.insert(String::from("user_id"), JsonData::String(user_id.clone()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn principal(input: &Input) -> Result<Principal, Box<HelperError>> {
    let text = if input.caller.role.as_deref() == Some("PROXY_ADMIN") {
        r#"{"principal_type":"human","subject":"admin","roles":["platform_admin"],"auth_method":"api_key"}"#
    } else {
        r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#
    };
    serde_json::from_str(text).or_value_error()
}

// The comparison view both sides answer: the fields of a ProxyException that never carry the raw detail text.
fn view(error_type: Option<&str>, param: Option<&str>, code: Option<&str>) -> Value {
    serde_json::json!({
        "type": error_type,
        "param": param,
        "code": code,
    })
}

// The guards and the premium gate answer before the master branch, so this port is never reached.
struct NoMasterRotation;

#[async_trait]
impl MasterKeyRotation for NoMasterRotation {
    async fn rotate(
        &self,
        _caller: &CreateCaller,
        _new_master_key: &SecretString,
    ) -> Result<(), CaughtFailure> {
        Ok(())
    }
}

// The no-database path answers before any grant runs, so this port is never reached either.
struct NoResourceGrants;

#[async_trait]
impl ResourceGrants for NoResourceGrants {
    async fn mcp_servers(
        &self,
        _permission: Option<&mut JsonData>,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        Ok(())
    }

    async fn search_tools(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        Ok(())
    }

    async fn vector_stores(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        Ok(())
    }
}
