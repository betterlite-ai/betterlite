use secrecy::SecretString;

use crate::aws_endpoints::live_reads::AwsEnvironment;

#[derive(Debug, Clone, Default)]
pub struct MantleGlobals {
    pub mantle_api_key: Option<SecretString>,
    pub mantle_api_base: Option<String>,
    pub mantle_region: Option<String>,
    pub aws_bearer_token: Option<SecretString>,
    pub aws_region_name: Option<String>,
    pub aws_region: Option<String>,
}

// the per-call answers of the credential stage in place of the names the sections read at load
impl From<&AwsEnvironment> for MantleGlobals {
    fn from(environment: &AwsEnvironment) -> Self {
        Self {
            mantle_api_key: environment.mantle_api_key.clone(),
            mantle_api_base: environment.mantle_api_base.clone(),
            mantle_region: environment.mantle_region.clone(),
            aws_bearer_token: environment.bearer_token.clone(),
            aws_region_name: environment.region_name.clone(),
            aws_region: environment.region.clone(),
        }
    }
}
