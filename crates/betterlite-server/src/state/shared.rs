pub mod general_settings;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;

pub struct Shared {
    pub bundled_catalog: Arc<ModelCatalog>,
    pub client: ProxiedClient,
    pub aws_credentials: AwsCredentialChain,
    pub environment: BTreeMap<String, String>,
}
