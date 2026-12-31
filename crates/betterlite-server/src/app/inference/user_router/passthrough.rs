mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughCallError, PassthroughReply, PassthroughRouterCalls,
};
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::dispatch::llm_passthrough::ports::PassthroughCallPort;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_passthrough::{ALLM_PASSTHROUGH_ROUTE, route_passthrough_call};
use serde::Serialize;

use super::{FALLBACK_FIELDS, UserRouter, UserRouterSource};
use crate::api::vector_store_routes::{ACCOUNT_FIELDS, valid_account};

pub(crate) struct CallerRouters {
    pub(crate) source: Arc<UserRouterSource>,
    pub(crate) caller: Arc<UserAPIKeyAuth>,
}

struct CallerPort {
    router: UserRouter,
    caller: Arc<UserAPIKeyAuth>,
}

#[async_trait]
impl UserRouterPorts<dyn PassthroughCallPort> for CallerRouters {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn PassthroughCallPort>, UserConfigRefusal> {
        Ok(Arc::new(CallerPort {
            router: self.source.build_checked(user_config).await?,
            caller: Arc::clone(&self.caller),
        }))
    }
}

impl UserRouterSource {
    pub(crate) async fn build_checked(
        &self,
        config: Json,
    ) -> Result<UserRouter, UserConfigRefusal> {
        if let Json::Object(fields) = &config {
            if let Some(Json::List(rows)) = fields.get("model_list") {
                rows.iter().try_for_each(check_deployment)?;
            }
            if let Some(defaults) = fields.get("default_litellm_params") {
                check_parameters(defaults, false)?;
            }
            for targets in FALLBACK_FIELDS
                .into_iter()
                .filter_map(|key| fields.get(key))
            {
                check_parameters(targets, true)?;
            }
        }
        self.build_for_call(config).await
    }
}

fn check_deployment(row: &Json) -> Result<(), UserConfigRefusal> {
    if let Json::Object(fields) = row
        && let Some(params) = fields.get("litellm_params")
    {
        check_parameters(params, false)?;
    }
    Ok(())
}

fn check_parameters(value: &Json, chain: bool) -> Result<(), UserConfigRefusal> {
    let fields = match value {
        Json::List(items) => {
            return items
                .iter()
                .try_for_each(|item| check_parameters(item, chain));
        }
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => return Ok(()),
    };
    // A group name can coincide with a credential field in a fallback map.
    if chain && fields.values().all(|item| matches!(item, Json::List(_))) {
        return fields
            .values()
            .try_for_each(|targets| check_parameters(targets, false));
    }
    for (name, field) in fields {
        let key = name.as_str();
        if key == "gigachat_auth_url" || (ACCOUNT_FIELDS.contains(&key) && !valid_account(field)) {
            return Err(UserConfigRefusal::Invalid {
                message: format!("user_config cannot set {key} to this value"),
                param: Some(name.clone()),
            });
        }
        check_parameters(field, FALLBACK_FIELDS.contains(&key))?;
    }
    Ok(())
}

impl PassthroughRouterCalls for CallerPort {
    async fn allm_passthrough_route(
        &self,
        args: PassthroughCallArgs,
    ) -> Result<PassthroughReply, PassthroughCallError> {
        let request = GenericRequest {
            call_type: ALLM_PASSTHROUGH_ROUTE.to_owned(),
            args: router_arguments(args).map_err(|error| PassthroughCallError::Routing {
                status: 400,
                message: error.to_string(),
            })?,
            logging: None,
            caller: Some(Arc::clone(&self.caller)),
        };
        route_passthrough_call(&self.router.calls.generic, request).await
    }
}

// Only JSON requests reach the user router. The pipeline leaves uploads in extra and routes explicit credentials separately.
fn router_arguments(args: PassthroughCallArgs) -> serde_json::Result<RequestMap> {
    let mut fields = args.extra;
    fields.insert("model".to_owned(), JsonValue::String(args.model));
    fields.insert("method".to_owned(), JsonValue::String(args.method));
    fields.insert("endpoint".to_owned(), JsonValue::String(args.endpoint));
    put(&mut fields, "request_headers", args.request_headers)?;
    put(
        &mut fields,
        "request_query_params",
        args.request_query_params,
    )?;
    put(&mut fields, "params", args.params)?;
    put(&mut fields, "cookies", args.cookies)?;
    if let Some(body) = args.json {
        fields.insert("json".to_owned(), body);
    }
    if let Some(data) = args.data {
        fields.insert("data".to_owned(), JsonValue::Object(data));
    }
    let content = args
        .content
        .map(|bytes| BTreeMap::from([("data_base64", STANDARD.encode(bytes))]));
    put(&mut fields, "content", content)?;
    let settings = args.client.map(|client| {
        BTreeMap::from([
            ("timeout_seconds", client.timeout.as_secs_f64()),
            (
                "connect_timeout_seconds",
                client.connect_timeout.as_secs_f64(),
            ),
        ])
    });
    put(&mut fields, "client", settings)?;
    serde_json::from_value(JsonValue::Object(fields))
}

fn put<Param>(fields: &mut Object, name: &str, value: Option<Param>) -> serde_json::Result<()>
where
    Param: Serialize,
{
    if let Some(item) = value {
        fields.insert(name.to_owned(), serde_json::to_value(item)?);
    }
    Ok(())
}
