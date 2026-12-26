use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_read_routes::BatchReadIds;
use betterlite_core::api::batch_route_support::fallback::check_fallback_unservable;
use betterlite_core::api::batch_route_support::runner::DATABASE_REQUIRED_MESSAGE;
use betterlite_core::api::batch_routes::{
    BATCH_ID, MODEL_CONTEXT, PROVIDER, ProviderHints, fallback, model_data,
};
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_credentials::routing::authorize_model_for_key;
use betterlite_core::api::file_routing_ids::batch::encode_batch_response_ids;
use betterlite_core::api::file_routing_ids::legacy::unified_batch_id;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_contract::GenericOutcome;
use secrecy::SecretString;

use super::Call;
use crate::api::batch_create_route::answer::{hidden_params, split_answer};
use crate::api::batch_create_route::failure::{detail_error, raised};
use crate::api::batch_create_route::provider::generic_status;
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::vector_file_resolution::{header_text, last_query_value};

const NO_ROUTER: &str = "LLM Router not initialized. Ensure models added to proxy.";

pub(super) struct Answer {
    pub(super) batch: BatchObject,
    pub(super) hidden: JsonMap,
}

impl Call<'_> {
    pub(super) async fn dispatch(
        &self,
        ids: &BatchReadIds,
        data: &mut JsonObject,
    ) -> Result<Answer, TuningError> {
        if let Some(id) = &ids.unified_model_id {
            self.grant(id).await?;
        }
        if let Some(model) = &ids.model_from_id {
            let credentials = self
                .route
                .access
                .credentials(self.principal, model, MODEL_CONTEXT)
                .await?;
            let original = get_original_file_id(self.batch_id);
            model_data(data, &credentials, &original);
            let name = text_of(&credentials, PROVIDER)
                .ok_or_else(|| raised(&"missing custom_llm_provider", None))?;
            let mut answer = self.direct(data, &name, &original, None).await?;
            encode_batch_response_ids(&mut answer.batch, model);
            tracing::debug!("Cancelled batch using model: {model}, original_id: {original}");
            return Ok(answer);
        }
        if let Some(decoded) = &ids.unified_batch_id {
            data.shift_remove(PROVIDER);
            return Box::pin(self.routed(ids, decoded, data)).await;
        }
        let (provider, key) = self.fallback_provider(data)?;
        self.direct(data, &provider, self.batch_id, key).await
    }

    fn fallback_provider(
        &self,
        data: &mut JsonObject,
    ) -> Result<(String, Option<SecretString>), TuningError> {
        let query = self.parts.uri.query();
        let hints = ProviderHints {
            path: self
                .provider
                .clone()
                .or_else(|| last_query_value(query, "provider")),
            header: header_text(&self.parts.headers, "custom-llm-provider"),
            query: last_query_value(query, PROVIDER),
        };
        let settings = &self.route.server.config.sections.batch_route_support;
        let missing = format!("No batch found with id '{}'.", self.batch_id);
        fallback(
            data,
            hints,
            |fields, name| self.apply_team(fields, name),
            |key, requested| {
                check_fallback_unservable(requested, key, settings, &missing)
                    .map_err(TuningError::Proxy)
            },
        )
    }

    async fn direct(
        &self,
        data: &JsonObject,
        provider: &str,
        id: &str,
        team_key: Option<SecretString>,
    ) -> Result<Answer, TuningError> {
        let call = self.route.provider.execute(data, provider, id, team_key);
        let batch = Box::pin(call)
            .await
            .map_err(|error| raised(&error, error.status()))?;
        let model = text_of(data, "model");
        let params = hidden_params(data, provider, model.as_deref());
        let hidden = transcode(&params).map_err(|error| raised(&error, None))?;
        Ok(Answer { batch, hidden })
    }

    async fn grant(&self, id: &str) -> Result<(), TuningError> {
        let access = &self.route.access;
        let catalog = access.catalog.current();
        let resolved = self.route.server.shared.router.get().and_then(|router| {
            let snapshot = router.catalog_snapshot();
            router
                .catalog_queries(&snapshot)
                .lookup
                .resolve_model_name(Some(id))
                .ok()
                .flatten()
        });
        let name = resolved
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(id);
        let granted =
            authorize_model_for_key(catalog.as_deref(), &access.grants, name, self.principal).await;
        granted.map_err(|denied| TuningError::Proxy(Box::new(denied)))
    }

    async fn routed(
        &self,
        ids: &BatchReadIds,
        decoded: &str,
        data: &mut JsonObject,
    ) -> Result<Answer, TuningError> {
        let installed = self.route.router.as_ref();
        if ids.executed {
            let error = if installed.is_none() {
                batch_error(500, NO_ROUTER)
            } else {
                batch_error(
                    400,
                    &DATABASE_REQUIRED_MESSAGE.replace("betterlite", "LiteLLM"),
                )
            };
            return Err(TuningError::Proxy(Box::new(error)));
        }
        let router = installed.ok_or_else(|| detail_error(500, &NO_ROUTER))?;
        let model = ids.unified_model_id.as_deref().ok_or_else(|| {
            detail_error(400, &"Invalid LiteLLM managed batch ID. Missing model_id.")
        })?;
        data.insert(String::from("model"), Json::Text(model.to_owned()));
        let raw = unified_batch_id(decoded).map_err(|error| raised(&error, None))?;
        data.insert(BATCH_ID.to_owned(), Json::Text(raw));
        let mut request = data.clone();
        request.shift_remove("model");
        let result = router
            .batch_call(BatchCall::Cancel, model, request)
            .await
            .map_err(|error| raised(&error, generic_status(&error)))?;
        let GenericOutcome::Json(body) = result else {
            return Err(raised(&"expected a batch response", None));
        };
        let (batch, mut hidden) = split_answer(&body).map_err(|error| raised(&error, None))?;
        stamp(&mut hidden, decoded, model);
        Ok(Answer { batch, hidden })
    }
}

pub(super) fn stamp(hidden: &mut JsonMap, decoded: &str, model: &str) {
    hidden.insert(
        String::from("unified_batch_id"),
        JsonValue::String(decoded.to_owned()),
    );
    let current = hidden.get("model_id").and_then(JsonValue::as_str);
    if current.is_none_or(str::is_empty) && !model.is_empty() {
        hidden.insert(
            String::from("model_id"),
            JsonValue::String(model.to_owned()),
        );
    }
}
