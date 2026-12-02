use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_read::ReadKwargs;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_openai::files::error::StatusError;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pre_call::key::PreCallKey;
use crate::pre_call_step::PreCall;

// The caller's key fields pre_call reads, kept as the serialized key so a field LiteLLM never sends stays absent
pub struct ReadKey {
    team_id: Option<String>,
    key_aliases: Option<JsonMap>,
    router_settings: Option<JsonValue>,
}

impl ReadKey {
    pub(super) fn from_auth(auth: &UserAPIKeyAuth) -> Self {
        let fields = match serde_json::to_value(auth) {
            Ok(JsonValue::Object(fields)) => fields,
            Ok(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            )
            | Err(_) => JsonMap::new(),
        };
        let team_id = fields
            .get("team_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let key_aliases = match fields.get("key_aliases") {
            Some(JsonValue::Object(aliases)) => Some(aliases.clone()),
            Some(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            )
            | None => None,
        };
        Self {
            team_id,
            key_aliases,
            router_settings: fields.get("router_settings").cloned(),
        }
    }
}

impl PreCallKey for ReadKey {
    fn team_id(&self) -> Option<&str> {
        self.team_id.as_deref()
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        self.key_aliases.as_ref()
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        self.router_settings.as_ref()
    }
}

// Which of the two decorated functions answers, for the catch's differing defaults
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

// One SDK call after routing: what B1029's handler runs, with the credentials its logger needs
pub struct ReadCall {
    pub operation: Operation,
    pub file_id: String,
    pub purpose: Option<String>,
    pub kwargs: ReadKwargs,
    pub trusted: Option<TrustedCredentials>,
}

// What the SDK answered: the list shape or file object, and the hidden params the response headers read
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReply {
    pub answer: ReadAnswer,
    pub hidden: JsonMap,
}

impl FileReply {
    pub(super) fn listing(&self) -> Option<&FileListing> {
        match &self.answer {
            ReadAnswer::File(_) => None,
            ReadAnswer::Listing(listing) => Some(listing),
        }
    }
}

// The exception a failed call carries into the shared catch, before the route picks its status
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileReadFailure {
    Http { status: u16, detail: String },
    // boxed to keep the failure under result_large_err's limit
    Proxy(Box<ProxyException>),
    // a non-HTTP exception such as a ValueError, whose catch default is 500
    Raised(String),
    // the OpenAI SDK's status error, whose type, param and code the caller's response keeps
    Status(Box<StatusError>),
}

#[async_trait]
pub trait FileReadSdk: Send + Sync {
    async fn read(&self, call: &ReadCall) -> Result<Option<FileReply>, FileReadFailure>;
}

#[async_trait]
pub trait FileReadHooks: Send + Sync {
    // Some replaces the response the hook returned; only an OpenAIFileObject replacement takes effect
    async fn success(
        &self,
        data: &mut JsonMap,
        response: &ListedResponse,
    ) -> Result<Option<ListedResponse>, FileReadFailure>;

    async fn failure(&self, data: &JsonMap, error: &FileReadFailure);

    fn success_status(&self, call_id: &str);
}

// Everything the two file read handlers read, with the credential sources injected by whoever mounts them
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
