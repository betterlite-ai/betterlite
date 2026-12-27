use std::convert::identity;
use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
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

fn entity<Row, Failure, Record, Extract>(
    result: Result<Option<Row>, Failure>,
    extract: Extract,
) -> Result<Option<Record>, SamplingEntityError>
where
    Failure: Display,
    Extract: FnOnce(Row) -> Record,
{
    result
        .map(|row| row.map(extract))
        .map_err(|error| SamplingEntityError::Lookup(error.to_string()))
}

#[async_trait]
impl SamplingEntities for Gateway {
    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, SamplingEntityError> {
        entity(self.ports.fetches.team(team_id).await, |cached| cached.team)
    }

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, SamplingEntityError> {
        let request = UserFetch {
            user_id,
            upsert: false,
        };
        entity(self.ports.fetches.user(request).await, identity)
    }

    async fn project(&self, project_id: &str) -> Result<Option<ProjectTable>, SamplingEntityError> {
        entity(self.ports.fetches.project(project_id).await, |cached| {
            cached.project
        })
    }
}

#[async_trait]
impl SamplingBudgetCheck for Gateway {
    async fn common_checks(
        &self,
        request: SamplingBudgetRequest<'_>,
    ) -> Result<(), CommonChecksError> {
        let http = chat_request(&self.state, request.token, request.request, Body::empty())
            .map_err(|error| CommonChecksError::other(error.to_string()))?;
        let caller = http.extensions().get::<AuthContext>();
        let Ok(StageInput::AuthCommonChecks(mut stage)) = stage_input(&http, caller, None) else {
            return Err(CommonChecksError::other(
                "MCP sampling checks unavailable".to_owned(),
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
