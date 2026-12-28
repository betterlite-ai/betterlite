use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::files::error::StatusError;
use betterlite_openai::files::records::FileDeleted;
use betterlite_provider::api::file_contracts::config::{BaseFilesConfig as _, FileParams};
use betterlite_provider::manus_files::ManusFilesConfig;
use betterlite_provider::manus_files::reply::decode_deleted_file;
use chrono::Utc;
use http::Method;
use secrecy::{ExposeSecret as _, SecretString};

use super::{
    ConfigDelete, Failure, FineTuningTimeout, Providers, ServerState, files_error, refused,
};

pub(super) struct Resource<'call> {
    pub(super) server: &'call ServerState,
    pub(super) id: &'call str,
    pub(super) params: DeleteParams<'call>,
    pub(super) deadline: Duration,
}

impl<'call> Resource<'call> {
    pub(super) fn for_delete(
        server: &'call ServerState,
        call: &ConfigDelete<'call, Providers<'_>>,
    ) -> Result<Self, Failure> {
        let seconds = match call.timeout {
            FineTuningTimeout::Seconds(value) => Some(value),
            FineTuningTimeout::Structured(values) => values.read,
        };
        let deadline = seconds
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|error| refused(500, &error))?
            .unwrap_or(server.shared.client.limits.read_timeout);
        Ok(Self {
            server,
            params: call.params.clone(),
            id: call.file_id,
            deadline,
        })
    }

    pub(super) fn manus_config(&self) -> ManusFilesConfig {
        let shared = &self.server.shared;
        let settings =
            ResourceSdkSettings::from(&self.server.config.sections.resource_sdk_settings);
        ManusFilesConfig {
            globals: GlobalCredentials {
                api_key: settings.api_key,
                api_base: settings.api_base,
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
            secrets: shared.secrets.as_ref().clone(),
            environment: shared.environment.clone(),
            clock: Box::new(|| Utc::now().timestamp()),
        }
    }

    pub(super) async fn manus(&self) -> Result<FileDeleted, Failure> {
        let config = self.manus_config();
        let mut params = FileParams::new();
        if let Some(base) = self.params.api_base {
            params.insert("api_base".to_owned(), JsonValue::from(base));
        }
        let (url, _query) = config
            .transform_delete_file_request(self.id, &FileParams::new(), &params)
            .await
            .map_err(|error| refused(500, &error))?;
        let mut fields = BTreeMap::new();
        config
            .validate_environment(&mut fields, self.params.api_key)
            .map_err(|error| refused(500, &error))?;
        let body = self.checked_body(&url, fields).await?;
        decode_deleted_file(&body).map_err(|error| refused(500, &error))
    }

    pub(super) async fn checked_body(
        &self,
        url: &str,
        fields: BTreeMap<String, String>,
    ) -> Result<Vec<u8>, Failure> {
        let reply = self.send(url, fields).await?;
        StatusError::check(reply.status, &reply.body).map_err(files_error)?;
        Ok(reply.body)
    }

    pub(super) async fn send(
        &self,
        url: &str,
        fields: BTreeMap<String, String>,
    ) -> Result<UpstreamResponse, Failure> {
        let mut headers = header_map(&fields).map_err(|error| refused(500, &error))?;
        for value in headers.values_mut() {
            value.set_sensitive(true);
        }
        let request = OutboundRequest {
            method: Method::DELETE,
            url: url.parse().map_err(|error| refused(500, &error))?,
            headers,
            body: RequestBody::Empty,
            query: Vec::new(),
            deadline: self.deadline,
        };
        self.server
            .shared
            .client
            .send_buffered(request)
            .await
            .map_err(|error| refused(500, &error))
    }

    pub(super) fn credential(&self, name: &str) -> Option<String> {
        self.params
            .credentials
            .and_then(|trusted| trusted.values.get(name))
            .map(SecretString::expose_secret)
            .map(str::to_owned)
    }
}
