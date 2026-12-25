use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::password_login::error::LoginError;
use betterlite_server_management::sso_browser_session::{DashboardKey, DashboardKeys, Issued};

use crate::app::management::onboarding::database::Database;
use crate::key_persistence::input::{GenerateKeyInput, RequestType, TableName};

// the SSO callback writes the key table alone: generate_key_helper_fn(request_type="key", table_name="key", **user_defined_values)
#[async_trait]
impl DashboardKeys for Database {
    async fn generate(&self, key: DashboardKey<'_>) -> Result<Issued, LoginError> {
        let values = key.values;
        let models = values
            .models
            .iter()
            .filter_map(|model| match model {
                JsonData::String(name) => Some(name.clone()),
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_) => None,
            })
            .collect();
        let defaults = GenerateKeyInput::default();
        let input = GenerateKeyInput {
            request_type: RequestType::Key,
            table_name: Some(TableName::Key),
            duration: Some(key.duration.to_owned()),
            key_max_budget: key.key_max_budget,
            spend: key.spend,
            team_id: Some(key.team_id.to_owned()),
            user_id: Some(values.user_id.clone()),
            user_email: values.user_email.clone(),
            user_role: values.user_role.clone(),
            max_budget: values.max_budget,
            budget_duration: values.budget_duration.clone(),
            models,
            ..defaults
        };
        let token = self.issue(&input).await?;
        Ok(Issued {
            user_id: values.user_id.clone(),
            token,
        })
    }
}
