use std::collections::BTreeMap;

use axum::http::{StatusCode, request::Parts};
use axum::response::Response;
use betterlite_auth::budget_primitives::carried::carried_metadata;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{JsonObject as BodyFields, RequestBodyInput};
use betterlite_core::api::request_intake::input::{IntakePrincipal, RequestIntakeInput};
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;

use super::{Handled, RagRoutes, rejection};
use crate::api::request_intake::IntakeCaller;
use crate::api::request_intake::request::request_facts;
use crate::api::vector_file_routes::failure::detail_response;
use crate::request_body::read_request_body;

impl RagRoutes {
    pub(super) fn body(&self, parts: &Parts, bytes: &[u8]) -> Handled<BodyFields> {
        let input = RequestBodyInput {
            method: parts.method.to_string(),
            route_path: parts.uri.path().to_owned(),
            headers: parts
                .headers
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.to_string(), value.to_str().ok()?.to_owned()))
                })
                .collect(),
            body: bytes.to_vec(),
            query_params: BTreeMap::new(),
            client_requested_model: None,
            cached_body: None,
            form_fields: None,
        };
        read_request_body(
            &input,
            &self.server.config.sections.request_body,
            &ApiLimits::default(),
        )
        .map(|result| result.body)
        .map_err(|error| Box::new(detail_response(error.facts().status, &error.to_string())))
    }

    pub(super) fn prepare(
        &self,
        caller: &IntakeCaller,
        key: &UserAPIKeyAuth,
    ) -> Handled<JsonObject> {
        let facts = request_facts(caller, &JsonObject::new());
        let client = ClientAddress {
            forwarded_for: facts.headers.get("x-forwarded-for").cloned(),
            client_host: facts.client_host.clone(),
        };
        let principal = principal(key).map_err(internal)?;
        let budget = carried_metadata(key).map_err(internal)?;
        let input = RequestIntakeInput {
            request: facts,
            principal: principal.clone(),
            version: Some(self.version.clone()),
            carried_budget: budget
                .into_iter()
                .map(|(name, raw)| serde_json::from_str(raw.get()).map(|value| (name, value)))
                .collect::<Result<_, _>>()
                .map_err(internal)?,
            data: JsonObject::new(),
        };
        let intake =
            self.server.request_intake.run(input).map_err(|error| {
                Box::new(detail_response(error.facts().status, &error.to_string()))
            })?;
        self.server
            .request_setup
            .run(RequestSetupInput {
                client,
                principal,
                data: intake.data,
                source: JsonObject::new(),
                metadata_variable_name: intake.metadata_variable_name,
            })
            .map(|result| result.data)
            .map_err(|error| Box::new(detail_response(error.facts().status, &error.to_string())))
    }
}

// Flattened budget decimals accept an omitted field but reject a null.
fn principal(key: &UserAPIKeyAuth) -> Result<IntakePrincipal, serde_json::Error> {
    let mut fields: Object = serde_json::from_value(serde_json::to_value(key)?)?;
    fields.retain(|_name, value| !value.is_null());
    let mut principal: IntakePrincipal = serde_json::from_value(serde_json::to_value(fields)?)?;
    principal.via_virtual_key = true;
    Ok(principal)
}

fn internal<E: ToString>(error: E) -> Box<Response> {
    let text = error.to_string();
    tracing::error!("RAG request setup failed: {text}");
    rejection(StatusCode::INTERNAL_SERVER_ERROR, text)
}
