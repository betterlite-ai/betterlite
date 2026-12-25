use betterlite_config::sections::regional_host_keys::Settings;
use betterlite_openai::minimax_chat;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::chat_nlp_cloud::NLP_CLOUD_DEFAULT_API_BASE;
use super::gateway::Regional;
use crate::compatible_providers::credentials::{Chains, Link, read_chains};
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Purpose, Resolved};

const MINIMAX_API_KEY: Link<'static> = Link::Variable("MINIMAX_API_KEY");
const MINIMAX_API_BASE: Link<'static> = Link::Variable("MINIMAX_API_BASE");
const NLP_CLOUD_API_KEY: Link<'static> = Link::Secret("NLP_CLOUD_API_KEY");
const NLP_CLOUD_API_BASE: Link<'static> = Link::Secret("NLP_CLOUD_API_BASE");
const VOLCENGINE_API_KEY: Link<'static> = Link::Variable("VOLCENGINE_API_KEY");
const ARK_API_KEY: Link<'static> = Link::Variable("ARK_API_KEY");
const DASHSCOPE_API_KEY: Link<'static> = Link::Variable("DASHSCOPE_API_KEY");
const QWENCLOUD_API_KEY: Link<'static> = Link::Variable("QWENCLOUD_API_KEY");
const QWEN_AI_PLATFORM_API_KEY: Link<'static> = Link::Variable("QWEN_AI_PLATFORM_API_KEY");

// the stage over the deployment's gateway runtime; a call without one keeps its deployment
pub(super) async fn stage(
    regional: Regional,
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    let (Some(purpose), Some(runtime)) = (Purpose::of(request), deployment.regional.clone()) else {
        return Ok(());
    };
    let passed = Passed::from(&*deployment);
    let answer = resolve(regional, purpose, passed, &runtime.keys, &runtime.secrets).await?;
    answer.apply(deployment);
    Ok(())
}

// the provider variables the MiniMax and NLP Cloud chat arms and the Volcengine and DashScope family embedding arms fall back to, each read only once every source before it is unset
pub async fn resolve(
    regional: Regional,
    purpose: Purpose,
    passed: Passed<'_>,
    keys: &Settings,
    secrets: &LiveSecrets,
) -> Result<Resolved, OperationError> {
    // the embedding arms send to the base they were passed, so only their key chain runs
    let owned = match purpose {
        Purpose::Chat => chat_chains(regional, passed, keys),
        Purpose::Embedding => {
            let litellm_key = Link::Key(keys.api_key.as_ref());
            embedding_key(regional, Link::Key(passed.api_key), litellm_key).map(|key| Chains {
                key,
                base: Vec::new(),
            })
        }
    };
    let Some(chains) = owned else {
        return Ok(Resolved {
            api_key: None,
            api_base: None,
        });
    };
    read_chains(&chains, secrets).await
}

// _complete_minimax and _complete_nlp_cloud: the passed key, the host's own litellm key, its variable, then litellm.api_key; the passed base, litellm.api_base, its variable, then the public base
fn chat_chains<'call>(
    regional: Regional,
    passed: Passed<'call>,
    keys: &'call Settings,
) -> Option<Chains<'call>> {
    let (own_key, key_name, base_name, public_base) = match regional {
        Regional::Minimax => (
            None,
            MINIMAX_API_KEY,
            MINIMAX_API_BASE,
            minimax_chat::DEFAULT_API_BASE,
        ),
        Regional::NlpCloud => (
            keys.nlp_cloud_key.as_ref(),
            NLP_CLOUD_API_KEY,
            NLP_CLOUD_API_BASE,
            NLP_CLOUD_DEFAULT_API_BASE,
        ),
        // GigaChat reads behind its token authenticator, and every other member's names are get_llm_provider's
        Regional::Gigachat
        | Regional::Dashscope
        | Regional::Qwencloud
        | Regional::QwenAiPlatform
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent
        | Regional::Volcengine => return None,
    };
    Some(Chains {
        key: vec![
            Link::Key(passed.api_key),
            Link::Key(own_key),
            key_name,
            Link::Key(keys.api_key.as_ref()),
        ],
        base: vec![
            Link::Text(passed.api_base),
            Link::Text(keys.api_base.as_deref()),
            base_name,
            Link::Text(Some(public_base)),
        ],
    })
}

// get_llm_provider's dynamic key names come right after the passed key; Volcengine's arm then reads ARK_API_KEY after litellm.api_key
fn embedding_key<'call>(
    regional: Regional,
    passed_key: Link<'call>,
    litellm_key: Link<'call>,
) -> Option<Vec<Link<'call>>> {
    match regional {
        Regional::Volcengine => Some(vec![
            passed_key,
            VOLCENGINE_API_KEY,
            litellm_key,
            ARK_API_KEY,
        ]),
        Regional::Dashscope => Some(vec![passed_key, DASHSCOPE_API_KEY, litellm_key]),
        Regional::Qwencloud => Some(vec![
            passed_key,
            QWENCLOUD_API_KEY,
            DASHSCOPE_API_KEY,
            litellm_key,
        ]),
        Regional::QwenAiPlatform => Some(vec![
            passed_key,
            QWEN_AI_PLATFORM_API_KEY,
            DASHSCOPE_API_KEY,
            litellm_key,
        ]),
        // GigaChat's embedding reads behind its token authenticator, and the rest have no regional embedding arm
        Regional::Gigachat
        | Regional::Minimax
        | Regional::NlpCloud
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent => None,
    }
}
