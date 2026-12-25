use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use self::live_chains::assistant_reads::{
    AdTokenRead, AssistantCredentials, AssistantReads, AzureOrder,
};
use self::live_chains::{AzureCredentials, LiveChainError, ReadAs, VertexTarget, live_value};

#[path = "resource_sdk_settings/tests.rs"]
mod tests;

pub mod live_chains;

#[path = "resource_sdk_settings/timeout.rs"]
pub mod timeout;

// get_azure_credentials and the assistant functions read AZURE_OPENAI_API_KEY before AZURE_API_KEY
pub(crate) const AZURE_KEYS: [&str; 2] = ["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"];
const AZURE_VERSION: [&str; 1] = ["AZURE_API_VERSION"];

#[derive(Clone, Debug, Default)]
pub struct ResourceSdkSettings {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_key: Option<SecretString>,
    pub azure_key: Option<SecretString>,
    pub azure_ad_token: Option<SecretString>,
    pub organization: Option<String>,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
    pub openai_base_url: Option<String>,
    pub openai_api_base: Option<String>,
    pub openai_api_key: Option<SecretString>,
    pub openai_organization: Option<String>,
    pub azure_api_base: Option<String>,
    pub azure_api_version: Option<String>,
    pub azure_openai_api_key: Option<SecretString>,
    pub azure_api_key: Option<SecretString>,
    pub vertexai_project: Option<String>,
    pub vertexai_location: Option<String>,
    pub vertexai_credentials: Option<SecretString>,
}

#[derive(Debug, Default)]
pub struct ResourceSdkRequestOptions {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub organization: Option<String>,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
    pub vertex_credentials: Option<SecretString>,
}

macro_rules! fallback_accessors {
    ($value:ty, $borrow:ident, $empty:expr; $(
        $method:ident: $request_field:ident => [$($setting:ident),*];
    )+) => {$(
        #[must_use]
        pub fn $method<'settings>(
            &'settings self,
            request: &'settings ResourceSdkRequestOptions,
        ) -> Option<&'settings $value> {
            let candidates = [request.$request_field.$borrow(), $(self.$setting.$borrow()),*];
            candidates.into_iter().flatten().find(|value| !($empty)(value))
        }
    )+};
}

impl ResourceSdkSettings {
    fallback_accessors! {
        str, as_deref, str::is_empty;
        azure_base: api_base => [api_base, azure_api_base];
        azure_version: api_version => [api_version, azure_api_version];
        openai_organization: organization => [organization, openai_organization];
        openai_api_version: api_version => [];
        azure_organization: organization => [];
        vertex_project: vertex_project => [vertex_project, vertexai_project];
        vertex_location: vertex_location => [vertex_location, vertexai_location];
    }

    fallback_accessors! {
        SecretString, as_ref, |value: &SecretString| value.expose_secret().is_empty();
        openai_api_key: api_key => [api_key, openai_key, openai_api_key];
        azure_api_key: api_key => [api_key, azure_key, azure_openai_api_key, azure_api_key];
        vertex_credentials: vertex_credentials => [vertexai_credentials];
    }

    #[must_use]
    pub fn openai_base(&self, request: &ResourceSdkRequestOptions) -> String {
        let candidates = [
            request.api_base.as_deref(),
            self.api_base.as_deref(),
            self.openai_base_url.as_deref(),
            self.openai_api_base.as_deref(),
        ];
        candidates
            .into_iter()
            .flatten()
            .find(|value| !value.is_empty())
            .unwrap_or("https://api.openai.com/v1")
            .to_owned()
    }

    // get_azure_credentials: base, version, then key, each read only when its tiers are unset
    pub async fn azure_credentials(
        &self,
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
    ) -> Result<AzureCredentials, LiveChainError> {
        self.azure_chains(
            request,
            secrets,
            AzureOrder::VersionThenKey,
            ReadAs::SecretStr,
        )
        .await
    }

    // the assistant functions' get_secret chains in the function's order, then AZURE_AD_TOKEN when asked
    pub async fn azure_assistant_credentials(
        &self,
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
        reads: AssistantReads,
    ) -> Result<AssistantCredentials, LiveChainError> {
        let AzureCredentials {
            api_base,
            api_version,
            api_key,
        } = self
            .azure_chains(request, secrets, reads.order, ReadAs::Secret)
            .await?;
        // the token has no tier before its name, and only an explicit null extra_body asks for it
        let env_ad_token = match reads.ad_token {
            AdTokenRead::FromEnvironment => {
                live_value(secrets, &[], &["AZURE_AD_TOKEN"], ReadAs::Secret).await?
            }
            AdTokenRead::Skip => None,
        };
        Ok(AssistantCredentials {
            api_base,
            api_version,
            api_key,
            env_ad_token,
        })
    }

    // the call's value, then litellm_settings', then azure_key for the key, then the names through the read kind
    async fn azure_chains(
        &self,
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
        order: AzureOrder,
        read: ReadAs,
    ) -> Result<AzureCredentials, LiveChainError> {
        let base = [&request.api_base, &self.api_base].map(Option::as_deref);
        let version = [&request.api_version, &self.api_version].map(Option::as_deref);
        let keys = [&request.api_key, &self.api_key, &self.azure_key];
        let key = keys.map(|tier| tier.as_ref().map(SecretString::expose_secret));
        let api_base = live_value(secrets, &base, &["AZURE_API_BASE"], read).await?;
        let version_first = match order {
            AzureOrder::VersionThenKey => {
                live_value(secrets, &version, &AZURE_VERSION, read).await?
            }
            AzureOrder::KeyThenVersion => None,
        };
        let api_key = live_value(secrets, &key, &AZURE_KEYS, read).await?;
        let api_version = match order {
            AzureOrder::VersionThenKey => version_first,
            AzureOrder::KeyThenVersion => {
                live_value(secrets, &version, &AZURE_VERSION, read).await?
            }
        };
        Ok(AzureCredentials {
            api_base: api_base.map(|value| value.expose_secret().to_owned()),
            api_version: api_version.map(|value| value.expose_secret().to_owned()),
            api_key,
        })
    }

    pub async fn vertex_target(
        &self,
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
    ) -> Result<VertexTarget, LiveChainError> {
        let project = [&request.vertex_project, &self.vertex_project].map(Option::as_deref);
        let location = [&request.vertex_location, &self.vertex_location].map(Option::as_deref);
        Ok(VertexTarget {
            project: live_value(secrets, &project, &["VERTEXAI_PROJECT"], ReadAs::SecretStr)
                .await?
                .map(|value| value.expose_secret().to_owned()),
            location: live_value(
                secrets,
                &location,
                &["VERTEXAI_LOCATION"],
                ReadAs::SecretStr,
            )
            .await?
            .map(|value| value.expose_secret().to_owned()),
        })
    }

    // vertex_credentials has no litellm_settings tier
    pub async fn vertex_credential_text(
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
    ) -> Result<Option<SecretString>, LiveChainError> {
        let tiers = [request
            .vertex_credentials
            .as_ref()
            .map(SecretString::expose_secret)];
        live_value(
            secrets,
            &tiers,
            &["VERTEXAI_CREDENTIALS"],
            ReadAs::SecretStr,
        )
        .await
    }
}
