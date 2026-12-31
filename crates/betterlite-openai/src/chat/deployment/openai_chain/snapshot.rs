use std::cell::Cell;
use std::collections::BTreeMap;

use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::provider_defaults_a::error::ProviderDefaultsError;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, resolve,
};

use super::DeploymentContext;

struct Snapshot<'call> {
    source: &'call dyn EnvironmentLookup,
    values: Cell<BTreeMap<String, String>>,
}

impl EnvironmentLookup for Snapshot<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        let value = self.source.lookup(name)?;
        let mut values = self.values.take();
        values.insert(name.to_owned(), value.clone());
        self.values.set(values);
        Some(value)
    }
}

impl DeploymentContext for ResolutionContext<'_, dyn EnvironmentLookup + '_> {
    fn environment(&self) -> &dyn EnvironmentLookup {
        self.environment
    }

    fn with_provider<T, F>(
        &self,
        request: &ResolutionRequest<'_>,
        select: F,
    ) -> Result<T, ResolutionError>
    where
        F: FnOnce(&ResolutionContext<'_>) -> Result<T, ResolutionError>,
    {
        let snapshot = Snapshot {
            source: self.environment,
            values: Cell::default(),
        };
        let inputs = ResolutionContext {
            catalog: self.catalog,
            known_model_names: self.known_model_names,
            custom_providers: self.custom_providers,
            environment: &snapshot,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        };
        // Endpoint inference can consult a key even with both values provided. No managed default is needed then.
        if request.api_key.is_none() || request.api_base.is_none() {
            match resolve(request, &inputs) {
                Ok(_)
                | Err(ResolutionError::DefaultsA {
                    source: ProviderDefaultsError::MissingMantleEndpoint,
                }) => {}
                Err(error) => return Err(error),
            }
        }
        let values = snapshot.values.take();
        select(&ResolutionContext {
            catalog: inputs.catalog,
            known_model_names: inputs.known_model_names,
            custom_providers: inputs.custom_providers,
            environment: &values,
            registry: inputs.registry,
            policies: inputs.policies,
            globals: inputs.globals,
        })
    }
}
