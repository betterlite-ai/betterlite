use async_trait::async_trait;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_openai::chat::response::ChatResponse;
use thiserror::Error;

// the get_team_object, get_user_object and get_project_object reads the access check makes; a read that fails only skips its check
#[async_trait]
pub trait SamplingEntities: Send + Sync {
    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, SamplingEntityError>;

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, SamplingEntityError>;

    async fn project(&self, project_id: &str) -> Result<Option<ProjectTable>, SamplingEntityError>;
}

#[derive(Debug, Error)]
pub enum SamplingEntityError {
    #[error("the entity lookup failed: {0}")]
    Lookup(String),
}

// common_checks as sampling hands it: the synthetic request body, the rows it already loaded and the key
pub struct SamplingBudgetRequest<'request> {
    pub body: &'request mut RequestData,
    pub team: Option<&'request LiteLLMTeamTable>,
    pub user: Option<&'request LiteLLMUserTable>,
    pub request: &'request SyntheticMcpRequest,
    pub token: &'request UserAPIKeyAuth,
}

#[async_trait]
pub trait SamplingBudgetCheck: Send + Sync {
    async fn common_checks(
        &self,
        request: SamplingBudgetRequest<'_>,
    ) -> Result<(), CommonChecksError>;
}

// add_litellm_data_to_request, proxy_logging_obj.pre_call_hook and llm_router.acompletion in that order
#[async_trait]
pub trait SamplingPipeline: Send + Sync {
    async fn enrich(
        &self,
        data: RequestData,
        request: &SyntheticMcpRequest,
        token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError>;

    async fn guardrails(
        &self,
        data: RequestData,
        token: &UserAPIKeyAuth,
    ) -> Result<RequestData, SamplingCallError>;

    async fn complete(&self, data: RequestData) -> Result<ChatResponse, SamplingCallError>;
}

#[derive(Debug, Error)]
pub enum SamplingCallError {
    #[error(transparent)]
    Propagated(Box<ProxyException>),
    #[error("{0}")]
    Failed(String),
}
