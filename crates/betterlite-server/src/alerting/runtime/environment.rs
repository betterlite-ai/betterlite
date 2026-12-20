use std::path::PathBuf;

use betterlite_config::loader::EnvironmentLookup;

// B4020's resolvers take a sized lookup; the runtime holds the trait object ProxyLogging passes in
pub(crate) struct SizedEnvironment<'environment> {
    pub(crate) environment: &'environment (dyn EnvironmentLookup + Send + Sync),
}

impl EnvironmentLookup for SizedEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.environment.lookup(name)
    }

    fn system_home(&self) -> Option<PathBuf> {
        self.environment.system_home()
    }
}
