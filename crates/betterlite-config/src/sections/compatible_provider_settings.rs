use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_secret;
use crate::sections::Section;
use crate::sections::{
    agent_host_settings, cometapi_embedding_credentials, compatible_embedding_settings,
    deepseek_identity, gdc_settings, host_identity_settings, hosted_chat_settings,
    openai_like_settings, resource_sdk_settings,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

pub const DEFAULT_COMETAPI_API_BASE: &str = "https://api.cometapi.com/v1";
pub const DEFAULT_COMPACTIFAI_API_BASE: &str = "https://api.compactif.ai/v1";

// The litellm module globals the compatible dispatchers read, plus the leaf sections they compose.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: gdc_settings::CallSettings,
}

// One struct reads every litellm_settings key the composed leaves need, because serde hands a map to one struct per call.
#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    openai_like_key: Option<SecretString>,
    cometapi_key: Option<SecretString>,
    gdc_key: Option<SecretString>,
    gdc_api_base: Option<String>,
    bytez_key: Option<SecretString>,
    api_base: Option<String>,
    api_version: Option<String>,
    api_key: Option<SecretString>,
    openai_key: Option<SecretString>,
    azure_key: Option<SecretString>,
    organization: Option<String>,
    vertex_project: Option<String>,
    vertex_location: Option<String>,
    vertex_ai_project: Option<String>,
    vertex_ai_location: Option<String>,
    inception_key: Option<SecretString>,
    drop_params: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    // litellm.api_base and litellm.api_key
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_like_key: Option<SecretString>,
    pub cometapi_key: Option<SecretString>,
    pub gdc_key: Option<SecretString>,
    pub gdc_api_base: Option<String>,
    pub bytez_key: Option<SecretString>,
    pub openai_like: openai_like_settings::Settings,
    pub agent_hosts: agent_host_settings::Settings,
    pub gdc: gdc_settings::Settings,
    pub host_identity: host_identity_settings::Settings,
    pub hosted_chat: hosted_chat_settings::Settings,
    pub deepseek: deepseek_identity::Settings,
    pub cometapi_credentials: cometapi_embedding_credentials::Settings,
    pub compatible_embedding: compatible_embedding_settings::Settings,
    pub cometapi_api_base: Option<String>,
    pub gdc_api_base_environment: Option<String>,
    pub gdc_api_key_environment: Option<SecretString>,
    pub bytez_api_key_environment: Option<SecretString>,
}

// Which compatible dispatcher resolves its request, and so which litellm globals it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatibleIdentity {
    Cometapi,
    Compactifai,
    Gdc,
    Bytez,
}

impl Settings {
    // LiteLLM's chains fall through empty values: explicit, global or leaf setting, environment alias.
    #[must_use]
    pub fn resolve_identity(
        &self,
        identity: CompatibleIdentity,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        match identity {
            CompatibleIdentity::Cometapi => self.resolve_cometapi(api_base, api_key),
            CompatibleIdentity::Compactifai => self.resolve_compactifai(api_base, api_key),
            CompatibleIdentity::Gdc => self.resolve_gdc(api_base, api_key),
            CompatibleIdentity::Bytez => self.resolve_bytez(api_key),
        }
    }

    fn resolve_cometapi(
        &self,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        let base = first_text([
            api_base,
            self.api_base.as_deref(),
            self.cometapi_api_base.as_deref(),
            None,
        ])
        .unwrap_or_else(|| DEFAULT_COMETAPI_API_BASE.to_owned());
        resolved_identity(
            Some(base),
            [
                api_key,
                self.cometapi_key.as_ref(),
                self.cometapi_credentials.api_key.as_ref(),
                self.api_key.as_ref(),
            ],
        )
    }

    fn resolve_compactifai(
        &self,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        let (base, host_key) = self.host_identity.resolve_compactifai(api_base, api_key);
        resolved_identity(
            Some(base),
            [Some(&host_key), self.api_key.as_ref(), None, None],
        )
    }

    fn resolve_gdc(
        &self,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        let configured_base =
            self.gdc_api_base
                .as_deref()
                .or(self.gdc.global.gdc_api_base.as_deref());
        let base = first_text([
            api_base,
            configured_base,
            self.gdc_api_base_environment.as_deref(),
            self.api_base.as_deref(),
        ]);
        resolved_identity(
            base,
            [
                api_key,
                self.gdc_key.as_ref(),
                self.gdc_api_key_environment.as_ref(),
                self.api_key.as_ref(),
            ],
        )
    }

    fn resolve_bytez(
        &self,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        resolved_identity(
            None,
            [
                api_key,
                self.bytez_key.as_ref(),
                self.bytez_api_key_environment.as_ref(),
                self.api_key.as_ref(),
            ],
        )
    }
}

fn first_text(values: [Option<&str>; 4]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_secret(values: [Option<&SecretString>; 4]) -> Option<SecretString> {
    values
        .into_iter()
        .flatten()
        .find(|key| !key.expose_secret().is_empty())
        .cloned()
}

fn resolved_identity(
    base: Option<String>,
    keys: [Option<&SecretString>; 4],
) -> (Option<String>, Option<SecretString>) {
    let key = first_secret(keys);
    (base, key)
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let components = convert_components(self.model_list, &self.litellm_settings, lookup)?;
        build_settings(self.litellm_settings, components, lookup)
    }
}

struct Components {
    resource: resource_sdk_settings::Settings,
    agent_hosts: agent_host_settings::Settings,
    gdc: gdc_settings::Settings,
    hosted_chat: hosted_chat_settings::Settings,
}

fn convert_components<L>(
    model_list: Vec<RawDeployment>,
    raw: &RawSettings,
    lookup: &L,
) -> Result<Components, ConfigError>
where
    L: EnvironmentLookup,
{
    let resource = resource_sdk_settings::Raw {
        settings: resource_sdk_settings::RawSettings {
            api_base: raw.api_base.clone(),
            api_version: raw.api_version.clone(),
            api_key: raw.api_key.clone(),
            openai_key: raw.openai_key.clone(),
            azure_key: raw.azure_key.clone(),
            organization: raw.organization.clone(),
            vertex_project: raw.vertex_project.clone(),
            vertex_location: raw.vertex_location.clone(),
        },
    }
    .convert(lookup)?;
    let mut agent_hosts = agent_host_settings::Raw::default().convert(lookup)?;
    agent_hosts.inception_key = resolve_secret(
        raw.inception_key.clone(),
        "litellm_settings.inception_key",
        lookup,
    )?;
    let mut hosted_chat = hosted_chat_settings::Raw::default().convert(lookup)?;
    hosted_chat.drop_params = raw.drop_params.unwrap_or(hosted_chat.drop_params);
    let mut gdc = gdc_settings::Raw::default().convert(lookup)?;
    gdc.deployments = model_list
        .into_iter()
        .map(|deployment| deployment.litellm_params)
        .collect();
    gdc.global = gdc_settings::GlobalSettings {
        api_base: raw.api_base.clone(),
        gdc_api_base: raw.gdc_api_base.clone(),
        vertex_project: raw.vertex_project.clone(),
        vertex_ai_project: raw.vertex_ai_project.clone(),
        vertex_location: raw.vertex_location.clone(),
        vertex_ai_location: raw.vertex_ai_location.clone(),
    };
    Ok(Components {
        resource,
        agent_hosts,
        gdc,
        hosted_chat,
    })
}

fn build_settings<L>(
    raw: RawSettings,
    components: Components,
    lookup: &L,
) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    Ok(Settings {
        api_base: components.resource.api_base,
        api_key: components.resource.api_key,
        openai_like_key: resolve_secret(
            raw.openai_like_key,
            "litellm_settings.openai_like_key",
            lookup,
        )?,
        cometapi_key: resolve_secret(raw.cometapi_key, "litellm_settings.cometapi_key", lookup)?,
        gdc_key: resolve_secret(raw.gdc_key, "litellm_settings.gdc_key", lookup)?,
        gdc_api_base: raw.gdc_api_base,
        bytez_key: resolve_secret(raw.bytez_key, "litellm_settings.bytez_key", lookup)?,
        openai_like: openai_like_settings::Raw::default().convert(lookup)?,
        agent_hosts: components.agent_hosts,
        gdc: components.gdc,
        host_identity: host_identity_settings::Raw::default().convert(lookup)?,
        hosted_chat: components.hosted_chat,
        deepseek: deepseek_identity::Raw::default().convert(lookup)?,
        cometapi_credentials: cometapi_embedding_credentials::Raw::default().convert(lookup)?,
        compatible_embedding: compatible_embedding_settings::Raw::default().convert(lookup)?,
        cometapi_api_base: lookup
            .lookup("COMETAPI_API_BASE")
            .filter(|value| !value.is_empty()),
        gdc_api_base_environment: lookup
            .lookup("GDC_API_BASE")
            .filter(|value| !value.is_empty()),
        gdc_api_key_environment: lookup
            .lookup("GDC_API_KEY")
            .filter(|value| !value.is_empty())
            .map(SecretString::from),
        bytez_api_key_environment: lookup
            .lookup("BYTEZ_API_KEY")
            .filter(|value| !value.is_empty())
            .map(SecretString::from),
    })
}
