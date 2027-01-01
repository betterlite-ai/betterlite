use betterlite_bedrock::aws_endpoints::live_reads::AwsEnvironment;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::{ChatRequest, execution::ChatError, execution::ChatExecutor};
use betterlite_provider::operation::OperationResult;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use http::HeaderMap;
use std::{sync::PoisonError, time::Duration};

use super::{CallAttempt, CallError, Runtimes, answer_chat, chat_mocks_resolve, provider_chat};

// OPENAI_SYSTEM_MESSAGES_FIRST_PROVIDERS; azure_text shares the Azure chat adapter, yet LiteLLM keeps its prompt in the sent order
const SYSTEM_FIRST_PROVIDERS: [&str; 2] = ["openai", "azure"];

impl Runtimes<'_> {
    #[must_use]
    pub(crate) fn inputs(self, deployment: &ChatDeployment) -> Deployment {
        let mut inputs = Deployment::from_chat(deployment);
        let slug = Provider::slug(deployment);
        // The shared xAI and Mistral adapter selects its API from the qualified name.
        if let DeploymentProvider::Unsupported { model } = &deployment.provider
            && matches!(slug, "xai" | "mistral" | "codestral")
        {
            inputs.model.clone_from(model);
        }
        inputs.anthropic = self.anthropic.cloned();
        inputs.regional = self.regional.cloned();
        inputs.self_hosted = self.self_hosted.cloned();
        inputs.subscription = self.subscription.cloned();
        inputs.legacy = self.legacy.and_then(|all| all.inputs(deployment));
        inputs.openai_system_messages_first =
            self.system_messages_first && SYSTEM_FIRST_PROVIDERS.contains(&slug);
        inputs
    }

    pub(crate) fn attempt_inputs(
        self,
        deployment: &ChatDeployment,
        attempt: Option<&CallAttempt>,
    ) -> Deployment {
        let mut inputs = self.inputs(deployment);
        let Some((_, signing)) = attempt.and_then(|kept| kept.bedrock.as_ref()) else {
            return inputs;
        };
        inputs.additional_drop_params.clone_from(&signing.dropped);
        let environment = inputs.aws_environment.insert(AwsEnvironment::default());
        environment.attempt_keys = Some(signing.clone());
        inputs
    }
}

pub(crate) async fn answer_attempt(
    executor: &ChatExecutor,
    request: &ChatRequest,
    deployment: &ChatDeployment,
    control: ControlOptions,
    (runtimes, attempt): (Runtimes<'_>, &CallAttempt),
) -> Result<(OperationResult, HeaderMap, Duration), CallError<ChatError>> {
    if chat_mocks_resolve(executor, deployment, request)? {
        return answer_chat(executor, request, deployment, control, runtimes).await;
    }
    if let Some(handed) = &attempt.handoff {
        let mut recorded = handed.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.push(merged_request(deployment, request));
    }
    let attempted = (runtimes, Some(attempt));
    provider_chat(executor, request, deployment, control, attempted).await
}
