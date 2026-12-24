use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;

use betterlite_core::agents::json::AgentJson;

use super::error::BackendAuthError;
use super::headers::HeaderPairs;

// the field AgentLitellmParams reads in databricks_oauth::config
const DATABRICKS_OAUTH_PARAM: &str = "databricks_oauth";

pub type AgentParams = BTreeMap<String, AgentJson>;

// B141 puts resolve_oauth_header behind this for the agent's databricks_oauth block
pub trait AppAuth: Sync {
    type Failure: Error + Send + Sync + 'static;

    fn resolve(
        &self,
        litellm_params: &AgentParams,
    ) -> impl Future<Output = Result<Option<HeaderPairs>, Self::Failure>> + Send;
}

// B8100's resolve_a2a_hop_auth_header, which answers for every agent without a databricks_oauth block
pub trait HopAuth: Sync {
    type Failure: Error + Send + Sync + 'static;

    fn resolve(
        &self,
        litellm_params: &AgentParams,
        custom_llm_provider: Option<&str>,
    ) -> impl Future<Output = Result<Option<HeaderPairs>, Self::Failure>> + Send;
}

pub async fn resolve_backend_auth<D, H>(
    databricks: &D,
    hop: &H,
    litellm_params: &AgentParams,
    custom_llm_provider: Option<&str>,
) -> Result<Option<HeaderPairs>, BackendAuthError<D::Failure, H::Failure>>
where
    D: AppAuth,
    H: HopAuth,
{
    // any value but null is a Databricks block, so false or {} reach the Databricks side, which names what is wrong with them
    let hop_only = matches!(
        litellm_params.get(DATABRICKS_OAUTH_PARAM),
        None | Some(AgentJson::Null)
    );
    if hop_only {
        hop.resolve(litellm_params, custom_llm_provider)
            .await
            .map_err(|source| BackendAuthError::Hop { source })
    } else {
        databricks
            .resolve(litellm_params)
            .await
            .map_err(|source| BackendAuthError::Databricks { source })
    }
}
