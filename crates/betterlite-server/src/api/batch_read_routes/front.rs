use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::batch_create_route::failure::{managed_error, pre_call_error};
use crate::api::batch_create_route::reply::BatchReply;
use crate::api::fine_tuning_reply;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// the caller the auth stage let in, as the management key the batch id routes hand their steps; a refusal is boxed for result_large_err
pub(in crate::api) fn admitted(
    request: &Request,
) -> Result<(AuthContext, UserAPIKeyAuth), Box<Response>> {
    let Some(context) = request.extensions().get::<AuthContext>().cloned() else {
        return Err(Box::new(fine_tuning_reply::unauthenticated()));
    };
    let Ok(key) = default_management_auth(context.principal.source_key.0.as_ref()) else {
        return Err(Box::new(fine_tuning_reply::unauthenticated()));
    };
    Ok((context, key))
}

// what retrieve_batch and cancel_batch read before their branches: the server, its pre-call step, the caller and the addressed id
pub(in crate::api) struct BatchIdCall<'call> {
    pub(in crate::api) server: &'call ServerState,
    pub(in crate::api) pre_call: &'call dyn PreCall<UserAPIKeyAuth>,
    pub(in crate::api) principal: &'call Principal,
    pub(in crate::api) key: &'call UserAPIKeyAuth,
    pub(in crate::api) parts: &'call Parts,
    pub(in crate::api) batch_id: &'call str,
}

impl<'call> BatchIdCall<'call> {
    // the managed-id requirement runs before the id is decoded, then the pre-call stage over {batch_id}; a failure comes back answered
    pub(in crate::api) async fn prepared(
        &self,
        route_type: RouteType,
    ) -> Result<JsonMap, Box<Response>> {
        let sections = &self.server.config.sections;
        let require = sections.file_upload_options.require_managed_files;
        let id = Some(self.batch_id);
        let checked = validate_managed_id(require, id, ResourceKind::Batch, None, self.principal);
        if let Err(error) = checked.await {
            let failure = managed_error(&error);
            return Err(Box::new(self.reply().fail(&failure, JsonMap::new()).await));
        }
        let mut fields = JsonMap::new();
        let batch_id = JsonValue::String(self.batch_id.to_owned());
        fields.insert(String::from("batch_id"), batch_id);
        let input = PreCallInput {
            data: fields,
            request: self.parts,
            key: self.key,
            route_type,
            version: Some(VERSION),
            model: None,
            skip_guardrails: false,
        };
        match self.pre_call.pre_call(input).await {
            Ok(output) => Ok(output.data),
            Err(error) => {
                let failure = pre_call_error(error.failure);
                Err(Box::new(self.reply().fail(&failure, error.data).await))
            }
        }
    }

    pub(in crate::api) const fn reply(&self) -> BatchReply<'call> {
        BatchReply {
            server: self.server,
            key: self.key,
            parts: self.parts,
        }
    }
}
