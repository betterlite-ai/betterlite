use std::collections::BTreeMap;

use crate::app::inference::google_sdk_call::converted as convert;
use crate::app::inference::router_calls::text_executors::{INVALID_ROW, failed};
use betterlite_config::sections::azure_credentials::{DEFAULT_SCOPE, DeploymentSettings};
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::sections::deployment_request_params::Raw as RawDefaults;
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::SecretString;

use super::{Configured, Credentials, EmbeddingDefaults, RowError, RowSource, Settings};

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

impl Settings {
    pub(in super::super) fn routed(mut self, args: &JsonObject) -> Result<Self, GenericError> {
        let aws = &mut self.credentials.aws;
        for (name, slot) in [
            ("aws_access_key_id", &mut aws.access_key_id),
            ("aws_secret_access_key", &mut aws.secret_access_key),
            ("aws_session_token", &mut aws.session_token),
            ("aws_web_identity_token", &mut aws.web_identity_token),
            ("azure_ad_token", &mut self.row.token),
        ] {
            match args.get(name) {
                Some(Json::Text(value)) if value.starts_with("os.environ/") => {}
                Some(Json::Text(value)) => *slot = Some(SecretString::from(value.as_str())),
                None | Some(Json::Null) => {}
                Some(_) => return Err(failed(400, &format!("Invalid {name}"))),
            }
        }
        Ok(self)
    }

    pub(in crate::routes::embeddings) fn direct(
        params: &JsonObject,
        lookup: &BTreeMap<String, String>,
    ) -> Result<Self, GenericError> {
        let input = Direct(params, lookup);
        let mut auth = azure_credentials::Settings::default();
        let token = input.azure("azure_ad_token")?.map(SecretString::from);
        let supplied = |value: &str| !value.is_empty();
        if input.field("azure_ad_token")?.is_some_and(supplied) {
            auth.explicit_token_rows.insert(0);
        }
        let scope = input.azure("azure_scope")?.unwrap_or(DEFAULT_SCOPE);
        auth.deployments.push(DeploymentSettings {
            tenant_id: input.azure("tenant_id")?.map(str::to_owned),
            client_id: input.azure("client_id")?.map(str::to_owned),
            client_secret: input.azure("client_secret")?.map(SecretString::from),
            azure_ad_token: token.clone(),
            azure_scope: scope.to_owned(),
            azure_username: input.azure("azure_username")?.map(str::to_owned),
            azure_password: input.azure("azure_password")?.map(SecretString::from),
        });
        let base = input.field("api_base")?;
        let configured = Configured {
            base: base.is_some_and(supplied),
            key: input.field("api_key")?.is_some_and(supplied),
        };
        let credentials = Credentials::at(0, &input.aws()?, &auth, base.map(str::to_owned))
            .ok_or_else(|| failed(400, INVALID_ROW))?;
        Ok(Self {
            configured,
            mock: None,
            verify: None,
            defaults: EmbeddingDefaults::default(),
            credentials,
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
    let mut azure = serde_json::from_str::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let (raw, _) = RawDefaults::parse(&document)?;
    let mut converted = raw.convert(lookup)?;
    let base = entry.litellm_params.api_base.clone();
    let credentials = Credentials::at(0, &aws, &azure, base).unwrap_or_default();
    let row = RowSource {
        params: converted.deployments.pop().unwrap_or_default(),
        api_version: entry.litellm_params.api_version.clone(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
        client: RowSource::client_options(params),
    };
    Ok(Settings {
        verify: entry.litellm_params.ssl_verify,
        configured: Configured::from(&entry.litellm_params),
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        credentials,
        defaults: converted.embeddings.pop().unwrap_or_default(),
        row,
    })
}
