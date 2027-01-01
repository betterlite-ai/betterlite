use betterlite_config::loader::EnvironmentLookup;
use secrecy::SecretString;

pub const WATSONX_IAM_URL: &str = "WATSONX_IAM_URL";
pub const WX_API_KEY: &str = "WX_API_KEY";
pub const WATSONX_API_KEY: &str = "WATSONX_API_KEY";
pub const WATSONX_APIKEY: &str = "WATSONX_APIKEY";
pub const WATSONX_ZENAPIKEY: &str = "WATSONX_ZENAPIKEY";
pub const WATSONX_TOKEN: &str = "WATSONX_TOKEN";
pub const WATSONX_API_BASE: &str = "WATSONX_API_BASE";
pub const WATSONX_URL: &str = "WATSONX_URL";
pub const WX_URL: &str = "WX_URL";
pub const WML_URL: &str = "WML_URL";
pub const WATSONX_PROJECT_ID: &str = "WATSONX_PROJECT_ID";
pub const WX_PROJECT_ID: &str = "WX_PROJECT_ID";
pub const PROJECT_ID: &str = "PROJECT_ID";
pub const WATSONX_REGION: &str = "WATSONX_REGION";
pub const WX_REGION: &str = "WX_REGION";
pub const REGION: &str = "REGION";
pub const WATSONX_DEPLOYMENT_SPACE_ID: &str = "WATSONX_DEPLOYMENT_SPACE_ID";
pub const WATSONX_SPACE_ID: &str = "WATSONX_SPACE_ID";
pub const WX_SPACE_ID: &str = "WX_SPACE_ID";
pub const SPACE_ID: &str = "SPACE_ID";

#[derive(Debug, Default)]
pub struct WatsonxEnvironment {
    pub watsonx_iam_url: Option<String>,
    pub wx_api_key: Option<SecretString>,
    pub watsonx_api_key: Option<SecretString>,
    pub watsonx_apikey: Option<SecretString>,
    pub watsonx_zenapikey: Option<SecretString>,
    pub watsonx_token: Option<SecretString>,
    pub watsonx_api_base: Option<String>,
    pub watsonx_url: Option<String>,
    pub wx_url: Option<String>,
    pub wml_url: Option<String>,
    pub watsonx_project_id: Option<String>,
    pub wx_project_id: Option<String>,
    pub project_id: Option<String>,
    pub watsonx_region: Option<String>,
    pub wx_region: Option<String>,
    pub region: Option<String>,
    pub watsonx_deployment_space_id: Option<String>,
    pub watsonx_space_id: Option<String>,
    pub wx_space_id: Option<String>,
    pub space_id: Option<String>,
}

impl WatsonxEnvironment {
    // each name as get_secret_str answers it, so an empty value counts as unset
    #[must_use]
    pub fn from_lookup(lookup: &dyn EnvironmentLookup) -> Self {
        let text = |name: &str| lookup.lookup(name).filter(|value| !value.is_empty());
        let secret = |name: &str| text(name).map(SecretString::from);
        Self {
            watsonx_iam_url: text(WATSONX_IAM_URL),
            wx_api_key: secret(WX_API_KEY),
            watsonx_api_key: secret(WATSONX_API_KEY),
            watsonx_apikey: secret(WATSONX_APIKEY),
            watsonx_zenapikey: secret(WATSONX_ZENAPIKEY),
            watsonx_token: secret(WATSONX_TOKEN),
            watsonx_api_base: text(WATSONX_API_BASE),
            watsonx_url: text(WATSONX_URL),
            wx_url: text(WX_URL),
            wml_url: text(WML_URL),
            watsonx_project_id: text(WATSONX_PROJECT_ID),
            wx_project_id: text(WX_PROJECT_ID),
            project_id: text(PROJECT_ID),
            watsonx_region: text(WATSONX_REGION),
            wx_region: text(WX_REGION),
            region: text(REGION),
            watsonx_deployment_space_id: text(WATSONX_DEPLOYMENT_SPACE_ID),
            watsonx_space_id: text(WATSONX_SPACE_ID),
            wx_space_id: text(WX_SPACE_ID),
            space_id: text(SPACE_ID),
        }
    }

    #[must_use]
    pub fn api_base(&self) -> Option<&str> {
        first_set(&[
            self.watsonx_api_base.as_deref(),
            self.watsonx_url.as_deref(),
            self.wx_url.as_deref(),
            self.wml_url.as_deref(),
        ])
    }
}

pub(crate) fn first_set<'env>(values: &[Option<&'env str>]) -> Option<&'env str> {
    values
        .iter()
        .copied()
        .flatten()
        .find(|value| !value.is_empty())
}
