use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_read::ReadKwargs;
use betterlite_core::api::file_provider_read::target::ReadAnswer;
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_openai::files::error::StatusError;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pre_call::key::PreCallKey;
use crate::pre_call::step_port::PreCall;

pub struct ReadKey {
    fields: JsonMap,
}

impl ReadKey {
    pub(super) fn from_auth(auth: &UserAPIKeyAuth) -> Self {
        let fields = match serde_json::to_value(auth) {
            Ok(JsonValue::Object(fields)) => fields,
            Ok(_) | Err(_) => JsonMap::new(),
        };
        Self { fields }
    }
}

impl PreCallKey for ReadKey {
    fn team_id(&self) -> Option<&str> {
        self.fields.get("team_id").and_then(JsonValue::as_str)
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        self.fields
            .get("key_aliases")
            .and_then(JsonValue::as_object)
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        self.fields.get("router_settings")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Retrieve,
    List,
}

impl Operation {
    pub(super) const fn function(self) -> &'static str {
        match self {
            Self::Retrieve => "retrieve_file",
            Self::List => "list_files",
        }
    }
}

#[derive(Clone)]
pub struct ReadCall {
    pub operation: Operation,
    pub file_id: String,
    pub purpose: Option<String>,
    pub kwargs: ReadKwargs,
    pub trusted: Option<TrustedCredentials>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReply {
    pub answer: ReadAnswer,
    pub hidden: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileReadFailure {
    Status(Box<StatusError>),
    Http { status: u16, detail: String },
    Proxy(Box<ProxyException>),
    Raised(String),
}

#[async_trait]
pub trait FileReadSdk: Send + Sync {
    async fn read(&self, call: &ReadCall) -> Result<Option<FileReply>, FileReadFailure>;
}

#[async_trait]
pub trait FileReadHooks: Send + Sync {
    async fn success(
        &self,
        data: &mut JsonMap,
        response: &ListedResponse,
    ) -> Result<Option<ListedResponse>, FileReadFailure>;

    async fn failure(&self, data: &JsonMap, error: &FileReadFailure);

    fn success_status(&self, call_id: &str);
}

pub struct FileReadState<Catalog, Grants> {
    pub pre_call: Arc<dyn PreCall<ReadKey>>,
    pub sdk: Arc<dyn FileReadSdk>,
    pub catalog: Option<Arc<Catalog>>,
    pub grants: Arc<Grants>,
    pub hooks: Arc<dyn FileReadHooks>,
    pub managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub require_managed_files: bool,
    pub request_body: RequestBodySettings,
    pub limits: ApiLimits,
    pub detailed_timing: DetailedTiming,
    pub version: String,
}
