use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::central_auth_checks::input::{CommonChecksRequest, UserFetch};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_mcp::mcp::sampling_handler::ports::{
    SamplingBudgetCheck, SamplingBudgetRequest, SamplingEntities, SamplingEntityError,
};

use super::Gateway;
use super::completion::chat_request;
use crate::auth::auth_common_checks::{prefetch, stage_input};
use crate::auth::auth_identity::{AuthContext, StageInput};
use crate::auth::central_auth_checks::policy::ProductionPolicy;

type Entity<Row> = Result<Option<Row>, SamplingEntityError>;

#[async_trait]
impl SamplingEntities for Gateway {
    async fn team(&self, team_id: &str) -> Entity<LiteLLMTeamTable> {
        let result = self.ports.fetches.team(team_id).await;
        result
            .map(|row| row.map(|cached| cached.team))
            .map_err(|error| SamplingEntityError::Lookup(error.to_string()))
    }

    async fn user(&self, user_id: &str) -> Entity<LiteLLMUserTable> {
        let request = UserFetch {
            user_id,
            upsert: false,
        };
        let result = self.ports.fetches.user(request).await;
        result.map_err(|error| SamplingEntityError::Lookup(error.to_string()))
    }

    async fn project(&self, project_id: &str) -> Entity<ProjectTable> {
        let result = self.ports.fetches.project(project_id).await;
        result
            .map(|row| row.map(|cached| cached.project))
            .map_err(|error| SamplingEntityError::Lookup(error.to_string()))
    }
}

#[async_trait]
impl SamplingBudgetCheck for Gateway {
    async fn common_checks(
        &self,
        request: SamplingBudgetRequest<'_>,
    ) -> Result<(), CommonChecksError> {
        let http = chat_request(&self.state, request.token, request.request)
            .map_err(|error| CommonChecksError::other(error.to_string()))?;
        let caller = http.extensions().get::<AuthContext>();
        let Ok(StageInput::AuthCommonChecks(mut stage)) = stage_input(&http, caller, None) else {
            return Err(CommonChecksError::other(
                "Missing MCP check stage".to_owned(),
            ));
        };
        let policy = ProductionPolicy {
            state: Arc::clone(&self.state),
            ports: Arc::clone(&self.ports),
            stage: (*stage).clone(),
            release: None,
            counter: None,
        };
        stage.rule = Some(policy.common_rule(&CommonChecksRequest {
            route: http.uri().path(),
            method: Some(http.method().as_str()),
            headers: http.headers(),
            query: &JsonObject::new(),
            body: request.body,
            token: request.token.clone(),
            team: request.team,
            team_cached: None,
            user: request.user,
            project: None,
            end_user: None,
            global_spend: None,
            skip_budget_checks: false,
        }));
        stage.body.clone_from(request.body);
        prefetch(&mut stage).await
    }
}
