use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;

use super::Runtimes;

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
}
