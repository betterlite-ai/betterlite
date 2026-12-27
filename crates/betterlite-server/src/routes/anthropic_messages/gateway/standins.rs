use std::convert::Infallible;
use std::future::{Future, ready};

use super::bridge::logging::BridgeLogging;
use super::bridge::summary;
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
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget};

// access, budget and rate seams answer allow: this route has no principal or database rows to read
pub(super) struct GatewayStandins;

// The router and direct editor paths resolve the summary deployment in the same executor.
pub(super) struct GatewayCompletion<'call> {
    pub(super) executor: &'call ChatExecutor,
    pub(super) summary_model: Option<&'call str>,
    pub(super) aliases: &'call AliasMap,
    pub(super) logging: Option<&'call BridgeLogging>,
}
#[async_trait]
impl SummaryCompletion for GatewayCompletion<'_> {
    async fn complete(
        &self,
        call: SummaryCall<'_>,
    ) -> Result<CompletionAnswer, SummaryCallFailure> {
        let Some(group) = self.summary_model else {
            return Err(SummaryCallFailure {
                message: String::from("no summary model is configured"),
            });
        };
        let target = self
            .aliases
            .get(group)
            .and_then(AliasTarget::resolved)
            .unwrap_or(group);
        let Some(deployment) = self.executor.deployments.iter().find(|deployment| {
            deployment.model_group == target || deployment.litellm_model == target
        }) else {
            return Err(SummaryCallFailure {
                message: format!("no model_list entry serves the summary model {group}"),
            });
        };
        let completion = ExecutorCompletion {
            executor: self.executor,
            deployment,
        };
        let Some(logging) = self.logging else {
            return completion.complete(call).await;
        };
        let started = summary::start(logging, &call, deployment, self.aliases);
        let answer = completion.complete(call).await?;
        if let Err(error) = started.and_then(|state| summary::log(&logging.success, state, &answer))
        {
            tracing::warn!(%error, "the compaction summary could not be logged");
        }
        Ok(answer)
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
    type Limiter = Self;
    type Error = Infallible;

    fn get_proxy_hook(&self, _hook: &str) -> Result<Option<&Self::Limiter>, Infallible> {
        Ok(None)
    }
}
