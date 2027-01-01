use secrecy::SecretString;

mod tests;

// create_thread reads the key chain before AZURE_API_VERSION, the other seven assistant functions the version first
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AzureOrder {
    VersionThenKey,
    KeyThenVersion,
}

// only an explicit null extra_body reads AZURE_AD_TOKEN; an absent one or a mapping never does
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdTokenRead {
    Skip,
    FromEnvironment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssistantReads {
    pub order: AzureOrder,
    pub ad_token: AdTokenRead,
}

#[derive(Debug, Clone, Default)]
pub struct AssistantCredentials {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub env_ad_token: Option<SecretString>,
}
