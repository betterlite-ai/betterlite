#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::resource_sdk_settings::Settings as ConfiguredSettings;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::files::records::{
    CreatePurpose, FileDeleted, FileKind, FileObject, FileUpload, FilesPurpose,
};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use crate::api::executed_batch_input::provider::FilesApiProbe;
use crate::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use crate::api::file_credentials::routing::{GrantRequest, ModelGrant};
use crate::api::file_provider_write::service::FileWrite;
use crate::api::file_provider_write::{
    DeleteTarget, FileWriteProviders, UploadInput, UploadTarget, WriteParams,
};
use crate::api::file_upload_routing::passthrough::DeploymentModels;
use crate::api::file_upload_routing::route::RouterFileCreate;
use crate::api::model_credentials::CredentialSource;
use crate::api::resource_sdk_settings::ResourceSdkSettings;
use crate::api::resource_sdk_settings::live_chains::fixtures::environment_only;

pub(super) type Upload = UploadInput<(), ()>;

pub(super) fn locked<Value>(slot: &Mutex<Value>) -> MutexGuard<'_, Value> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn principal() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"tester","auth_method":"api_key"}"#)
        .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("scripted failure")]
pub(super) struct Fail;

// the router as these tests script it: credentials by model id, get_model_list rows by name, and every credential read in order
#[derive(Default)]
pub(super) struct Router {
    pub(super) credentials: IndexMap<String, JsonObject>,
    pub(super) lists: IndexMap<String, Vec<JsonObject>>,
    pub(super) reads: Mutex<Vec<String>>,
}

impl Router {
    pub(super) fn with(credentials: &[(&str, &str)]) -> Self {
        let mut router = Self::default();
        for (model, text) in credentials {
            router.credentials.insert((*model).to_owned(), object(text));
        }
        router
    }

    pub(super) fn reads(&self) -> Vec<String> {
        locked(&self.reads).clone()
    }
}

impl CredentialSource for Router {
    type Error = Fail;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Fail> {
        locked(&self.reads).push(format!("credentials {model_id}"));
        Ok(self.credentials.get(model_id).cloned())
    }
}

impl CredentialCatalog for Router {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, Fail> {
        Ok(self.credentials.keys().cloned().collect())
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, Fail> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, Fail> {
        Ok(Vec::new())
    }

    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, Fail> {
        Ok(None)
    }
}

impl DeploymentModels for Router {
    fn model_list(
        &self,
        model_name: &str,
        _team_id: Option<&str>,
    ) -> Result<Vec<JsonObject>, Fail> {
        Ok(self.lists.get(model_name).cloned().unwrap_or_default())
    }
}

// the grant check: the models it was asked about, and the ones it refuses
#[derive(Default)]
pub(super) struct Grants {
    pub(super) denied: Vec<String>,
    pub(super) asked: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelGrant<Router> for Grants {
    type Error = Fail;

    async fn authorize(&self, request: &GrantRequest<'_, Router>) -> Result<(), Fail> {
        locked(&self.asked).push(request.model.to_owned());
        if self.denied.iter().any(|model| model == request.model) {
            return Err(Fail);
        }
        Ok(())
    }
}

// B1048's probe answering in order, true for an upstream without a Files API
#[derive(Default)]
pub(super) struct Probe {
    pub(super) answers: Mutex<VecDeque<bool>>,
    pub(super) seen: Mutex<Vec<String>>,
}

#[async_trait]
impl FilesApiProbe for Probe {
    async fn lacks_files_api(&self, api_base: &str, _api_key: Option<&str>) -> bool {
        locked(&self.seen).push(api_base.to_owned());
        locked(&self.answers).pop_front().unwrap_or(false)
    }
}

pub(super) struct Resolution {
    catalog: Arc<ModelCatalog>,
    names: BTreeSet<String>,
    environment: BTreeMap<String, String>,
}

impl Resolution {
    pub(super) fn new() -> Self {
        Self {
            catalog: BundledCatalog::default().get(),
            names: BTreeSet::new(),
            environment: BTreeMap::new(),
        }
    }

    pub(super) fn context(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.names,
            custom_providers: &self.names,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }
}

// what the OpenAI SDK upload was handed
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Sent {
    pub(super) api_base: Option<String>,
    pub(super) api_key: Option<String>,
    pub(super) filename: Option<String>,
}

// the SDK side of B1028: every upload it was asked for, answering with the file id it is given
#[derive(Default)]
pub(super) struct Providers {
    pub(super) file_id: String,
    pub(super) sent: Mutex<Vec<Sent>>,
}

impl FileWriteProviders for Providers {
    type Config = ProviderId;
    type Logger = ();
    type Client = ();
    type Error = Fail;

    fn files_config(&self, _provider: ProviderId) -> Option<ProviderId> {
        None
    }

    fn upload(
        &self,
        target: UploadTarget<'_, Self>,
    ) -> impl Future<Output = Result<FileObject, Fail>> + Send {
        let sent = match target {
            UploadTarget::OpenAi { call, data } | UploadTarget::Azure { call, data, .. } => Sent {
                api_base: call.api_base,
                api_key: call.api_key.map(|key| key.expose_secret().to_owned()),
                filename: data.file.filename,
            },
            UploadTarget::Config(upload) => Sent {
                api_base: upload.api_base.map(str::to_owned),
                api_key: None,
                filename: upload.data.file.filename,
            },
        };
        locked(&self.sent).push(sent);
        ready(Ok(file_object(&self.file_id)))
    }

    fn delete(
        &self,
        _target: DeleteTarget<'_, Self>,
    ) -> impl Future<Output = Result<FileDeleted, Fail>> + Send {
        ready(Err(Fail))
    }
}

pub(super) fn file_object(id: &str) -> FileObject {
    FileObject {
        id: id.to_owned(),
        bytes: 2,
        created_at: 1,
        filename: "input.jsonl".to_owned(),
        object: FileKind::File,
        purpose: FilesPurpose::Batch,
        status: None,
        expires_at: None,
        status_details: None,
    }
}

fn started() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap()
}

fn call_id() -> Uuid {
    Uuid::nil()
}

pub(super) fn file_write<'deps>(
    providers: Providers,
    resolution: &'deps ResolutionContext<'deps>,
) -> FileWrite<'deps, Providers> {
    FileWrite {
        providers,
        settings: ResourceSdkSettings::from(&ConfiguredSettings::default()),
        resolution,
        clock: started,
        call_ids: call_id,
        secrets: environment_only(&[]),
    }
}

pub(super) fn upload(purpose: CreatePurpose) -> Upload {
    UploadInput {
        file: FileUpload {
            filename: Some("input.jsonl".to_owned()),
            content_type: Some("application/jsonl".to_owned()),
            data: b"{}\n".to_vec(),
        },
        purpose,
        expires_after: None,
        custom_llm_provider: None,
        extra_headers: None,
        extra_body: None,
        params: WriteParams {
            api_base: None,
            api_key: None,
            api_version: None,
            organization: None,
            timeout: None,
            request_timeout: None,
            max_retries: None,
            passthrough: None,
            litellm_call_id: None,
            id: None,
            logger: Some(()),
            client: None,
            credentials: None,
        },
    }
}

// Router.acreate_file as B8353 will answer it: the models it was asked to balance
#[derive(Default)]
pub(super) struct Balancer {
    pub(super) models: Mutex<Vec<String>>,
}

#[async_trait]
impl RouterFileCreate<(), ()> for Balancer {
    type Error = Fail;

    async fn acreate_file(&self, model: &str, _request: &Upload) -> Result<FileObject, Fail> {
        locked(&self.models).push(model.to_owned());
        Ok(file_object("file-balanced"))
    }
}
