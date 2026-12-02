use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;

// The empty expansion context the file routes hand B1020: MIT carries no managed-file BYOK rows.
pub(super) struct TeamContext {
    credentials: CredentialSnapshot,
}

impl TeamContext {
    pub(super) fn new() -> Self {
        Self {
            credentials: CredentialSnapshot::new(Vec::new()),
        }
    }

    pub(super) fn get(&self) -> ExpansionContext<'_> {
        ExpansionContext {
            providers: self,
            credentials: &self.credentials,
            deployments: None,
        }
    }
}

impl ProviderModels for TeamContext {
    fn valid_models(
        &self,
        _provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        None
    }
}
