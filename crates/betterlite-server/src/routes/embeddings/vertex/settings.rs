use std::collections::BTreeMap;

use crate::app::inference::google_sdk_call::converted as convert;
use crate::app::inference::router_calls::text_executors::{CREDENTIALS, INVALID_ROW, failed};
use betterlite_config::sections::azure_credentials::{DEFAULT_SCOPE, DeploymentSettings};
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::sections::deployment_request_params::Raw as RawDefaults;
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::SecretString;

use super::{Configured, EmbeddingDefaults, RowError, RowSource, Settings};

struct Direct<'a>(&'a JsonObject, &'a BTreeMap<String, String>);

impl Direct<'_> {
    fn field(&self, key: &str) -> Result<Option<&str>, GenericError> {
        match self.0.get(key) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Text(value)) if !value.starts_with("os.environ/") => Ok(Some(value)),
            Some(_) => Err(failed(400, &format!("Invalid {key}"))),
        }
    }

    fn aws(&self) -> Result<bedrock_settings::Settings, GenericError> {
        let value = |key| self.field(key).map(|item| item.map(str::to_owned));
        let secret = |key| self.field(key).map(|item| item.map(SecretString::from));
        let region = value("aws_region_name")?;
        let endpoint = value("aws_bedrock_runtime_endpoint")?;
        let env = self.1;
        let bearer = env.get("AWS_BEARER_TOKEN_BEDROCK").map(String::as_str);
        let settings = bedrock_settings::AwsSettings {
            access_key_id: secret("aws_access_key_id")?,
            secret_access_key: secret("aws_secret_access_key")?,
            session_token: secret("aws_session_token")?,
            web_identity_token: secret("aws_web_identity_token")?,
            session_name: value("aws_session_name")?,
            profile_name: value("aws_profile_name")?,
            role_name: value("aws_role_name")?,
            sts_endpoint: value("aws_sts_endpoint")?,
            external_id: value("aws_external_id")?,
            session_tags: convert(self.0.get("aws_session_tags"))?,
            region_name: None,
            role_arn: env.get("AWS_ROLE_ARN").cloned(),
            web_identity_token_file: env.get("AWS_WEB_IDENTITY_TOKEN_FILE").cloned(),
            bearer_token: bearer.map(SecretString::from),
        };
        Ok(bedrock_settings::Settings {
            deployments: vec![settings.with_environment(env)],
            embedding_targets: vec![(region, endpoint)],
        })
    }

    fn azure(&self, name: &str) -> Result<Option<&str>, GenericError> {
        let var = format!("AZURE_{}", name.trim_start_matches("azure_").to_uppercase());
        let given = self.field(name)?.filter(|value| !value.is_empty());
        Ok(given.or_else(|| self.1.get(&var).map(String::as_str)))
    }
}

fn azure_row(identity: DeploymentSettings, explicit: bool) -> azure_credentials::Settings {
    let mut azure = azure_credentials::Settings::default();
    azure.deployments.push(identity);
    if explicit {
        azure.explicit_token_rows.insert(0);
    }
    azure
}

pub(super) fn startup_auth(
    config: &Config,
    index: usize,
) -> Option<(bedrock_settings::Settings, azure_credentials::Settings)> {
    let bedrock = &config.sections.bedrock_settings;
    let aws = bedrock_settings::Settings {
        deployments: vec![bedrock.deployments.get(index)?.clone()],
        embedding_targets: vec![bedrock.embedding_targets.get(index)?.clone()],
    };
    let source = &config.sections.azure_credentials;
    let identity = source.deployments.get(index)?.clone();
    let explicit = source.explicit_token_rows.contains(&index);
    Some((aws, azure_row(identity, explicit)))
}

struct Overrides<'args> {
    values: &'args JsonObject,
    deployment: Option<&'args JsonObject>,
}

fn reference_error(name: &str) -> GenericError {
    failed(
        400,
        &format!("Invalid {name}: environment references are not accepted in a request"),
    )
}

fn apply_field<'args, T: From<&'args str>>(
    args: &Overrides<'args>,
    name: &str,
    slot: &mut Option<T>,
) -> Result<(), GenericError> {
    match args.values.get(name) {
        Some(field @ Json::Text(value)) if value.starts_with("os.environ/") => {
            // Live catalog rows can retain a reference already resolved into the typed identity.
            if args.deployment.and_then(|row| row.get(name)) != Some(field) {
                return Err(reference_error(name));
            }
        }
        Some(Json::Text(value)) => *slot = Some(T::from(value.as_str())),
        None | Some(Json::Null) => {}
        Some(_) => return Err(failed(400, &format!("Invalid {name}"))),
    }
    Ok(())
}

impl Settings {
    // Check before the router merges in deployment values, even if the request repeats one verbatim.
    pub(in super::super) fn validate_overrides(args: &JsonObject) -> Result<(), GenericError> {
        for name in CREDENTIALS.split_whitespace() {
            if matches!(args.get(name), Some(Json::Text(value)) if value.starts_with("os.environ/"))
            {
                return Err(reference_error(name));
            }
        }
        Ok(())
    }

    pub(in super::super) fn routed(
        mut self,
        values: &JsonObject,
        deployment: Option<&JsonObject>,
    ) -> Result<Self, GenericError> {
        let args = &Overrides { values, deployment };
        let invalid = || failed(500, INVALID_ROW);
        let aws = self.aws.deployments.first_mut().ok_or_else(invalid)?;
        let identity = self.azure.deployments.first_mut().ok_or_else(invalid)?;
        apply_field(args, "aws_access_key_id", &mut aws.access_key_id)?;
        apply_field(args, "aws_secret_access_key", &mut aws.secret_access_key)?;
        apply_field(args, "aws_session_token", &mut aws.session_token)?;
        apply_field(args, "aws_web_identity_token", &mut aws.web_identity_token)?;
        apply_field(args, "tenant_id", &mut identity.tenant_id)?;
        apply_field(args, "client_id", &mut identity.client_id)?;
        apply_field(args, "client_secret", &mut identity.client_secret)?;
        apply_field(args, "azure_username", &mut identity.azure_username)?;
        apply_field(args, "azure_password", &mut identity.azure_password)?;
        let mut scope = None;
        apply_field(args, "azure_scope", &mut scope)?;
        if let Some(value) = scope {
            identity.azure_scope = value;
        }
        let mut token: Option<SecretString> = None;
        apply_field(args, "azure_ad_token", &mut token)?;
        if let Some(value) = token {
            identity.azure_ad_token = Some(value.clone());
            self.azure.explicit_token_rows.insert(0);
            self.row.token = Some(value);
        }
        Ok(self)
    }

    pub(in crate::routes::embeddings) fn direct(
        params: &JsonObject,
        lookup: &BTreeMap<String, String>,
    ) -> Result<Self, GenericError> {
        let input = Direct(params, lookup);
        let token = input.azure("azure_ad_token")?.map(SecretString::from);
        let supplied = |value: &str| !value.is_empty();
        let explicit = input.field("azure_ad_token")?.is_some_and(supplied);
        let scope = input.azure("azure_scope")?.unwrap_or(DEFAULT_SCOPE);
        let identity = DeploymentSettings {
            tenant_id: input.azure("tenant_id")?.map(str::to_owned),
            client_id: input.azure("client_id")?.map(str::to_owned),
            client_secret: input.azure("client_secret")?.map(SecretString::from),
            azure_ad_token: token.clone(),
            azure_scope: scope.to_owned(),
            azure_username: input.azure("azure_username")?.map(str::to_owned),
            azure_password: input.azure("azure_password")?.map(SecretString::from),
        };
        let base = input.field("api_base")?;
        let configured = Configured {
            base: base.is_some_and(supplied),
            key: input.field("api_key")?.is_some_and(supplied),
        };
        Ok(Self {
            configured,
            mock: None,
            verify: None,
            defaults: EmbeddingDefaults::default(),
            aws: input.aws()?,
            azure: azure_row(identity, explicit),
            base: base.map(str::to_owned),
            row: RowSource {
                params: DeploymentRequestParams::default(),
                api_version: input.field("api_version")?.map(str::to_owned),
                token,
                client: JsonObject::new(),
            },
        })
    }
}

pub(super) fn catalog(
    entry: &ModelDeployment,
    params: &JsonObject,
    encoded: &str,
    lookup: &BTreeMap<String, String>,
) -> Result<Settings, RowError> {
    // The caller can still select a mock after routing, even for a provider without a live adapter.
    let document = format!(r#"{{"model_list":[{encoded}]}}"#);
    let aws = serde_json::from_str::<bedrock_settings::Raw>(&document)?.convert(lookup)?;
    let azure = serde_json::from_str::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let (raw, _) = RawDefaults::parse(&document)?;
    let mut converted = raw.convert(lookup)?;
    let identity = azure.deployments.first();
    let row = RowSource {
        params: converted.deployments.pop().unwrap_or_default(),
        api_version: entry.litellm_params.api_version.clone(),
        token: identity.and_then(|auth| auth.azure_ad_token.clone()),
        client: RowSource::client_options(params),
    };
    Ok(Settings {
        verify: entry.litellm_params.ssl_verify,
        configured: Configured::from(&entry.litellm_params),
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        aws,
        azure,
        base: entry.litellm_params.api_base.clone(),
        defaults: converted.embeddings.pop().unwrap_or_default(),
        row,
    })
}
