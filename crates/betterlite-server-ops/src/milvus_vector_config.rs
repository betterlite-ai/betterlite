use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_openai::milvus_vector_store::{
    MilvusEnv, MilvusParams, get_auth_credentials, get_complete_url,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_passthrough::passthrough_azure_milvus::VectorStoreParams;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use error::MilvusConfigError;

pub mod error;
mod tests;

const MILVUS_API_BASE: &str = "MILVUS_API_BASE";

// the Milvus arms of the pass-through VectorProviderPort, LiteLLM's MilvusVectorStoreConfig for provider milvus
pub struct MilvusProviderPorts {
    pub secrets: Arc<SecretLookup>,
    pub environment: BTreeMap<String, String>,
}

impl MilvusProviderPorts {
    pub async fn complete_url(
        &self,
        litellm_params: &VectorStoreParams,
    ) -> Result<String, MilvusConfigError> {
        let environment_base = self
            .secrets
            .get_secret_str(&self.environment, MILVUS_API_BASE, None)
            .await?;
        let milvus_env = MilvusEnv {
            api_key: None,
            api_base: environment_base.map(|base| base.expose_secret().to_owned()),
        };
        get_complete_url(litellm_params.api_base.as_deref(), &milvus_env)
            .map_err(MilvusConfigError::Milvus)
    }
}

// get_auth_credentials reads only the store's own key, so no environment reaches it
pub fn auth_headers(
    litellm_params: &VectorStoreParams,
) -> Result<IndexMap<String, String>, MilvusConfigError> {
    let params = MilvusParams {
        api_key: litellm_params.api_key.clone(),
        milvus_db_name: None,
        milvus_partition_names: None,
        milvus_text_field: None,
        litellm_embedding_model: None,
    };
    let headers = get_auth_credentials(&params)?;
    Ok(headers
        .into_iter()
        .map(|(name, value)| (name, value.expose_secret().to_owned()))
        .collect())
}
