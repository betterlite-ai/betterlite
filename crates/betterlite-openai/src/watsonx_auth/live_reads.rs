use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use super::credentials::param_set;
use super::environment::{
    PROJECT_ID, REGION, SPACE_ID, WATSONX_API_BASE, WATSONX_API_KEY, WATSONX_APIKEY,
    WATSONX_DEPLOYMENT_SPACE_ID, WATSONX_IAM_URL, WATSONX_PROJECT_ID, WATSONX_REGION,
    WATSONX_SPACE_ID, WATSONX_TOKEN, WATSONX_URL, WATSONX_ZENAPIKEY, WML_URL, WX_API_KEY,
    WX_PROJECT_ID, WX_REGION, WX_SPACE_ID, WX_URL,
};
use super::types::WatsonxParams;

mod tests;

// get_watsonx_credentials starts at WATSONX_APIKEY and generate_iam_token at WX_API_KEY, as LiteLLM has them
const CREDENTIAL_KEYS: [&str; 4] = [
    WATSONX_APIKEY,
    WATSONX_API_KEY,
    WX_API_KEY,
    WATSONX_ZENAPIKEY,
];
const IAM_KEYS: [&str; 4] = [
    WX_API_KEY,
    WATSONX_API_KEY,
    WATSONX_APIKEY,
    WATSONX_ZENAPIKEY,
];
const BASES: [&str; 4] = [WATSONX_API_BASE, WATSONX_URL, WX_URL, WML_URL];
const PROJECTS: [&str; 3] = [WATSONX_PROJECT_ID, WX_PROJECT_ID, PROJECT_ID];
const REGIONS: [&str; 3] = [WATSONX_REGION, WX_REGION, REGION];
const SPACES: [&str; 4] = [
    WATSONX_DEPLOYMENT_SPACE_ID,
    WATSONX_SPACE_ID,
    WX_SPACE_ID,
    SPACE_ID,
];

// the key and base chains a call goes on to, since neither its own value nor a param set them
pub struct CredentialReads {
    pub key: bool,
    pub base: bool,
}

impl CredentialReads {
    // `api_key or pop("apikey")` and `api_base or pop("url", pop("api_base", pop("base_url")))`, before the pops
    #[must_use]
    pub fn from_call(
        params: &WatsonxParams,
        api_key: Option<&SecretString>,
        api_base: Option<&str>,
    ) -> Self {
        let popped_base = params
            .get("url")
            .or_else(|| params.get("api_base"))
            .or_else(|| params.get("base_url"));
        let key_passed = api_key.is_some_and(|key| !key.expose_secret().is_empty());
        let base_passed = api_base.is_some_and(|base| !base.is_empty());
        Self {
            key: !(key_passed || param_set(params.get("apikey"))),
            base: !(base_passed || param_set(popped_base)),
        }
    }

    // _get_base_url's `api_base or` chain, on a call whose key needs no chain
    #[must_use]
    pub fn base_only(api_base: Option<&str>) -> Self {
        Self {
            key: false,
            base: api_base.is_none_or(str::is_empty),
        }
    }
}

// what validate_environment sees before it reads a name: an Authorization header, the call's params and key
pub struct AuthNames<'call> {
    pub authorized: bool,
    pub params: &'call WatsonxParams,
    pub api_key: Option<&'call SecretString>,
}

// get_watsonx_credentials' key chain, then its base chain, each only when reads asks for it
pub async fn credential_names(
    reads: CredentialReads,
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), SecretLookupError> {
    if reads.key {
        read_chain(&CREDENTIAL_KEYS, secrets, answers).await?;
    }
    if reads.base {
        read_chain(&BASES, secrets, answers).await?;
    }
    Ok(())
}

// validate_environment reads WATSONX_TOKEN and WATSONX_ZENAPIKEY both, and the IAM names only when neither answered
pub async fn auth_names(
    call: AuthNames<'_>,
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), SecretLookupError> {
    if call.authorized {
        return Ok(());
    }
    let token = param_set(call.params.get("token"))
        || read_chain(&[WATSONX_TOKEN], secrets, answers).await?;
    let zen = param_set(call.params.get("zen_api_key"))
        || read_chain(&[WATSONX_ZENAPIKEY], secrets, answers).await?;
    if token || zen {
        return Ok(());
    }
    // generate_iam_token raises "API key is required" before WATSONX_IAM_URL when its own chain answers nothing
    let keyed = call.api_key.is_some() || read_chain(&IAM_KEYS, secrets, answers).await?;
    if keyed {
        read_chain(&[WATSONX_IAM_URL], secrets, answers).await?;
    }
    Ok(())
}

// _get_api_params reads the project, region and space chains in that order, each only when its param is None
pub async fn api_param_names(
    params: &WatsonxParams,
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), SecretLookupError> {
    let region_unset = pair_missing(params, "region_name", "region")
        && pair_missing(params, "watsonx_region_name", "watsonx_region");
    let chains: [(bool, &[&str]); 3] = [
        (
            pair_missing(params, "project_id", "watsonx_project"),
            &PROJECTS,
        ),
        (region_unset, &REGIONS),
        (params.get("space_id").is_none_or(Value::is_null), &SPACES),
    ];
    for (unset, chain) in chains {
        if unset {
            read_chain(chain, secrets, answers).await?;
        }
    }
    Ok(())
}

// `dict.pop(outer, dict.pop(inner, None)) is None`: a present outer key wins even when it holds None
fn pair_missing(params: &WatsonxParams, outer: &str, inner: &str) -> bool {
    params
        .get(outer)
        .or_else(|| params.get(inner))
        .is_none_or(Value::is_null)
}

// first_str answers the value, so it goes under the chain's first name, the field from_lookup's chains read first
async fn read_chain(
    chain: &[&str],
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<bool, SecretLookupError> {
    let answer = secrets.first_str(chain).await?;
    let (Some(value), Some(first)) = (answer, chain.first()) else {
        return Ok(false);
    };
    answers.insert((*first).to_owned(), value.expose_secret().to_owned());
    Ok(true)
}
