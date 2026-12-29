use std::fmt;
use std::sync::Arc;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_openai::api::batch_records::CreateBatchRequest;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::files::records::{FileDeleted, FileObject};
use betterlite_vertex::google_native_content::response::NativeResponse;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_batch_records::response::BatchList;
use betterlite_vertex::vertex_rag_ingest::execution::StoreOutcome;
use uuid::Uuid;

pub mod batches;
pub mod download;
pub mod files;
pub mod gateway;
pub mod native;
pub mod retrieval;
mod tests;

// B010's OperationRequest tests build this variant from its bare name, so a call's data travels in the prepared deployment and its operation
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VertexServiceRequest;

// one deployment's own Vertex settings from its litellm_params, so a call never borrows another model's project or credentials
#[derive(Clone)]
pub struct VertexServicePrepared {
    pub credentials: Option<Arc<ConfiguredCredentials>>,
    pub project: Option<String>,
    pub location: Option<String>,
    pub api_base: Option<String>,
    pub custom_endpoint: bool,
    pub storage: files::Storage,
}

impl fmt::Debug for VertexServicePrepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VertexServicePrepared")
            .field("project", &self.project)
            .field("location", &self.location)
            .field("api_base", &self.api_base)
            .field("custom_endpoint", &self.custom_endpoint)
            .finish_non_exhaustive()
    }
}

// the pooled client, the SSRF-checked GET the tuned endpoint lookup and the batch read use, the token cache and the zone timestamps render in
pub struct Services<'call, Transport, Fetch> {
    pub transport: &'call Transport,
    pub fetcher: &'call Fetch,
    pub credentials: &'call CredentialCache,
    pub local: &'call LocalTimeContext,
}

pub enum BatchOperation<'call> {
    Create {
        request: &'call CreateBatchRequest,
        display_id: Uuid,
    },
    Retrieve {
        batch_id: &'call str,
    },
    List {
        after: Option<&'call str>,
        limit: Option<i64>,
    },
    Cancel {
        batch_id: &'call str,
    },
}

pub enum VertexServiceResult {
    AgentEngine(native::AgentConfig),
    File(Box<FileObject>),
    Deleted(FileDeleted),
    Generated(Box<NativeResponse>),
    Ingested(StoreOutcome),
    Batch(Box<BatchObject>),
    Batches(Box<BatchList>),
}
