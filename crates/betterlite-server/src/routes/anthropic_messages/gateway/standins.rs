use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::view::ModelAccessView;
use betterlite_auth::model_budget_limiter::enforcement::BudgetSubject;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::summary_execution::completion::{
    ExecutorCompletion, SummaryCall, SummaryCallFailure, SummaryCompletion,
};
use betterlite_core::api::summary_execution::extract::CompletionAnswer;
use betterlite_core::api::summary_model_access::checks::{ObjectCall, SummaryModelChecks};
use betterlite_core::api::summary_model_access::error::PolicyFailure;
use betterlite_core::api::summary_model_access::repositories::SummaryAccessRepositories;
use betterlite_core::api::summary_model_limits::budget::SummaryModelBudgets;
use betterlite_core::api::summary_model_limits::error::LimiterFailure;
use betterlite_core::api::summary_model_limits::fields::BudgetMap;
use betterlite_core::api::summary_model_limits::rate::{
    BaseDescriptorRequest, DescriptorScope, LimiterCapability, ProxyHooks, ReadOnlyCheck,
    SummaryDescriptor, SummaryRateLimiter,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_error::error::ErrorClass;
use betterlite_openai::chat::execution::ChatExecutor;

// access, budget and rate seams answer allow: this route has no principal or database rows to read
pub(super) struct GatewayStandins;

// the editor's fallback completion, over the deployment the summary model names in this executor
pub(super) struct GatewayCompletion {
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) summary_model: Option<String>,
}
#[async_trait]
impl SummaryCompletion for GatewayCompletion {
    async fn complete(
        &self,
        call: SummaryCall<'_>,
    ) -> Result<CompletionAnswer, SummaryCallFailure> {
        let Some(group) = self.summary_model.as_deref() else {
            return Err(SummaryCallFailure {
                message: String::from("no summary model is configured"),
            });
        };
        let Some(deployment) = self.executor.deployments.iter().find(|deployment| {
            deployment.model_group == group || deployment.litellm_model == group
        }) else {
            return Err(SummaryCallFailure {
                message: format!("no model_list entry serves the summary model {group}"),
            });
        };
        ExecutorCompletion {
            executor: self.executor.as_ref(),
            deployment,
        }
        .complete(call)
        .await
    }
}

type Access<'router> = Option<&'router dyn ModelAccessView>;
type UserRow<'row> = &'row LiteLLMUserTable;
type ProjectRow<'row> = &'row ProjectTable;
type Check = Result<(), PolicyFailure<Infallible>>;

impl SummaryModelChecks for GatewayStandins {
    type Failure = Infallible;

    fn object_call(&self, _router: Access<'_>, _call: &ObjectCall<'_>) -> Check {
        Ok(())
    }

    fn user_call(&self, _router: Access<'_>, _model: &str, _user: UserRow<'_>) -> Check {
        Ok(())
    }

    fn project_call(&self, _router: Access<'_>, _model: &str, _project: ProjectRow<'_>) -> Check {
        Ok(())
    }
}

impl SummaryAccessRepositories for GatewayStandins {
    type Failure = Infallible;

    fn user(
        &self,
        _user_id: &str,
        _user_id_upsert: bool,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, Infallible>> + Send {
        ready(Ok(None))
    }

    fn project(
        &self,
        _project_id: &str,
    ) -> impl Future<Output = Result<Option<ProjectTable>, Infallible>> + Send {
        ready(Ok(None))
    }

    fn membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> impl Future<Output = Result<Option<LiteLLMTeamMembership>, Infallible>> + Send {
        ready(Ok(None))
    }
}

impl SummaryModelBudgets for GatewayStandins {
    fn within_model_budget(
        &self,
        _subject: &BudgetSubject<'_>,
        _model_max_budget: &BudgetMap,
        _model: &str,
    ) -> impl Future<Output = Result<(), ErrorClass>> + Send {
        ready(Ok(()))
    }
}

impl SummaryRateLimiter for GatewayStandins {
    type Failure = Infallible;

    fn supports(&self, _capability: LimiterCapability) -> bool {
        false
    }

    fn create_rate_limit_descriptors(
        &self,
        _request: &BaseDescriptorRequest<'_>,
    ) -> Result<Vec<SummaryDescriptor>, LimiterFailure<Infallible>> {
        Ok(Vec::new())
    }

    fn add_scope_descriptors(
        &self,
        _scope: DescriptorScope,
        _principal: &UserAPIKeyAuth,
        _requested_model: &str,
        _descriptors: &mut Vec<SummaryDescriptor>,
    ) -> Result<(), LimiterFailure<Infallible>> {
        Ok(())
    }

    fn should_rate_limit(
        &self,
        _check: &ReadOnlyCheck<'_>,
    ) -> impl Future<Output = Result<Option<String>, LimiterFailure<Infallible>>> + Send {
        ready(Ok(None))
    }
}

impl ProxyHooks for GatewayStandins {
    type Limiter = GatewayStandins;
    type Error = Infallible;

    fn get_proxy_hook(&self, _hook: &str) -> Result<Option<&Self::Limiter>, Infallible> {
        Ok(None)
    }
}
