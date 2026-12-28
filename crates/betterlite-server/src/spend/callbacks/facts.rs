use betterlite_db::spend_attribution::access_groups::debitable_model_access_groups;
use betterlite_logging::langfuse_projections::steering::truthiness;
use betterlite_logging::spend_metadata::access_groups::{
    AccessGroupSources, request_model_access_groups,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;

use super::json::{cost_of, decimal_of, object_of, text_of};
use super::tracker::{CostTracker, TrackError};
use crate::spend::failure::fields::request_tags_for_cost_tracking;

// The values a charge reads out of the call once, before any settlement or cache work.
pub struct Facts<'facts> {
    pub sl_object: Option<&'facts JsonObject>,
    pub response_cost: Option<Decimal>,
    pub token: Option<&'facts str>,
    pub key_alias: Option<&'facts str>,
    pub user_id: Option<&'facts str>,
    pub team_id: Option<&'facts str>,
    pub org_id: Option<&'facts str>,
    pub project_id: Option<&'facts str>,
    pub end_user_id: Option<&'facts str>,
    pub end_user_max_budget: Option<Decimal>,
    pub agent_id: Option<&'facts str>,
    pub tags: Option<Json>,
    pub groups: Vec<String>,
}

impl<'facts> Facts<'facts> {
    pub fn read(
        kwargs: &'facts JsonObject,
        metadata: &'facts JsonObject,
        end_user_id: Option<&'facts str>,
        tracker: &CostTracker,
    ) -> Result<Self, TrackError> {
        let sl_object = object_of(kwargs.get("standard_logging_object"));
        let response_cost = match sl_object {
            Some(fields) => cost_of(fields.get("response_cost"))?,
            None => cost_of(kwargs.get("response_cost"))?,
        };
        let litellm_params = object_of(kwargs.get("litellm_params"));
        let metadata_json = Json::Object(metadata.clone());
        Ok(Self {
            sl_object,
            response_cost,
            token: spend_key(metadata),
            key_alias: text_of(metadata.get("user_api_key_alias")),
            user_id: text_of(metadata.get("user_api_key_user_id")),
            team_id: text_of(metadata.get("user_api_key_team_id")),
            org_id: text_of(metadata.get("user_api_key_org_id")),
            project_id: text_of(metadata.get("user_api_key_project_id")),
            end_user_id,
            end_user_max_budget: decimal_of(metadata.get("user_api_end_user_max_budget")),
            agent_id: text_of(metadata.get("billing_agent_id"))
                .or_else(|| text_of(metadata.get("agent_id"))),
            tags: request_tags_for_cost_tracking(
                kwargs.get("standard_logging_object"),
                Some(&metadata_json),
            )
            .cloned(),
            groups: debit_groups(sl_object, litellm_params, tracker),
        })
    }
}

fn spend_key(metadata: &JsonObject) -> Option<&str> {
    metadata
        .get("user_api_key")
        .filter(|value| truthiness(value))
        .and_then(|value| text_of(Some(value)))
}

fn debit_groups(
    sl_object: Option<&JsonObject>,
    litellm_params: Option<&JsonObject>,
    tracker: &CostTracker,
) -> Vec<String> {
    let attributed = request_model_access_groups(&AccessGroupSources {
        standard_logging_object: sl_object,
        litellm_params,
        auth_groups: None,
    });
    let model_id = sl_object.and_then(|fields| text_of(fields.get("model_id")));
    debitable_model_access_groups(&attributed, model_id, (tracker.deployments)().as_deref())
}
