use std::sync::Arc;

use crate::router_batch_calls::DeploymentCredentials;
use crate::router_batch_calls::file::FileUploads;

// The router calls B10143's attempt runs: batch create, B8353's batch cancel and vector store create on one picked deployment, and the file upload, which calls every healthy deployment once.
pub(crate) enum OneDeploymentCall {
    Create,
    Cancel(Arc<dyn DeploymentCredentials>),
    VectorCreate,
    File(Box<FileUploads>),
}

// function_name is what _update_kwargs_with_deployment receives, probe the fake user message the pick or the healthy list sees, and original_function and metadata_key what the fallback walk sets first.
pub(crate) struct CallNames {
    pub(crate) function_name: &'static str,
    pub(crate) call_type: &'static str,
    pub(crate) probe: &'static str,
    pub(crate) original_function: &'static str,
    pub(crate) metadata_key: &'static str,
}

// _get_router_metadata_variable_name keeps the batch's own metadata separate from routing metadata.
const BATCH_METADATA: &str = "litellm_metadata";

const CREATE: CallNames = CallNames {
    function_name: "_acreate_batch",
    call_type: "acreate_batch",
    probe: "files-api-fake-text",
    original_function: "_acreate_batch",
    metadata_key: BATCH_METADATA,
};

const CANCEL: CallNames = CallNames {
    function_name: "_acancel_batch",
    call_type: "acancel_batch",
    probe: "batch-api-fake-text",
    original_function: "_acancel_batch",
    metadata_key: BATCH_METADATA,
};

// avector_store_create runs no fallback walk, so its walk names are never read.
const VECTOR_CREATE: CallNames = CallNames {
    function_name: "avector_store_create",
    call_type: "avector_store_create",
    probe: "vector-store-api-fake-text",
    original_function: "avector_store_create",
    metadata_key: BATCH_METADATA,
};

// acreate_file runs _update_kwargs_before_fallbacks with its default metadata key.
const FILE: CallNames = CallNames {
    function_name: "acreate_file",
    call_type: "acreate_file",
    probe: "files-api-fake-text",
    original_function: "_acreate_file",
    metadata_key: "metadata",
};

impl OneDeploymentCall {
    pub(crate) const fn names(&self) -> &'static CallNames {
        match self {
            Self::Create => &CREATE,
            Self::Cancel(_) => &CANCEL,
            Self::VectorCreate => &VECTOR_CREATE,
            Self::File(_) => &FILE,
        }
    }
}
