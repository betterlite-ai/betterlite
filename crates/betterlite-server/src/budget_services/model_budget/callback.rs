use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::model_budget_limiter::cache::ModelBudgetCache;
use betterlite_auth::model_budget_limiter::charging::{
    ChargeMetadata, PayloadIdentity, SuccessEvent, log_success_event,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::ModelBudgetPorts;

pub(crate) const CALLBACK_NAME: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";

const KEY_MAX_BUDGET: &str = "user_api_key_model_max_budget";
const TEAM_MAX_BUDGET: &str = "user_api_key_team_model_max_budget";
const USER_MAX_BUDGET: &str = "user_api_key_user_model_max_budget";
const END_USER_MAX_BUDGET: &str = "user_api_key_end_user_model_max_budget";

struct EventBudgets {
    key: Option<BTreeMap<String, JsonData>>,
    team: Option<BTreeMap<String, JsonData>>,
    user: Option<BTreeMap<String, JsonData>>,
    end_user: Option<BTreeMap<String, JsonData>>,
}

// async_log_success_event charges every entity whose budget map the key carried into the call
#[async_trait]
impl<C: ModelBudgetCache + 'static> CallbackLogger for ModelBudgetPorts<C> {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = event.payload.as_ref();
        let budgets = event_budgets(&event.litellm_metadata);
        let success = SuccessEvent {
            model_group: payload.model_group.as_deref(),
            model: Some(payload.model.as_str()),
            response_cost: payload.response_cost,
            metadata: ChargeMetadata {
                key_max_budget: budgets.key.as_ref(),
                team_max_budget: budgets.team.as_ref(),
                user_max_budget: budgets.user.as_ref(),
                end_user_max_budget: budgets.end_user.as_ref(),
            },
            payload: PayloadIdentity {
                key_hash: payload.metadata.user_api_key_hash.as_deref(),
                team_id: payload.metadata.user_api_key_team_id.as_deref(),
                user_id: payload.metadata.user_api_key_user_id.as_deref(),
                end_user: payload.end_user.as_deref(),
                end_user_id: payload.metadata.user_api_key_end_user_id.as_deref(),
            },
            call_type: Some(payload.call_type.as_str()),
            batch_id: response_id(payload.response.as_ref()),
        };
        log_success_event(self.limiter.as_ref(), Some(&success))
            .await
            .map_err(|error| LoggerError::Delivery {
                callback: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })
    }
}

fn event_budgets(metadata: &IndexMap<String, Json>) -> EventBudgets {
    EventBudgets {
        key: budget_map(metadata.get(KEY_MAX_BUDGET)),
        team: budget_map(metadata.get(TEAM_MAX_BUDGET)),
        user: budget_map(metadata.get(USER_MAX_BUDGET)),
        end_user: budget_map(metadata.get(END_USER_MAX_BUDGET)),
    }
}

fn budget_map(value: Option<&Json>) -> Option<BTreeMap<String, JsonData>> {
    let stored = value?;
    let Json::Object(_) = stored else {
        return None;
    };
    let text = serde_json::to_string(stored).ok()?;
    serde_json::from_str(&text).ok()
}

// response_obj.get("id") for the batch dedup marker, only when the response really carries a string id
fn response_id(response: Option<&Json>) -> Option<&str> {
    let Json::Object(fields) = response? else {
        return None;
    };
    match fields.get("id")? {
        Json::Text(id) => Some(id.as_str()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
