mod calls;
pub mod ports;
mod tests;

use self::ports::{Assistants, Container, EmbeddingFactory, Engine, Moderation, Responses, Search};
use crate::router_call_contract::{error::GenericError, executors::GenericExecutors};
use pastey::paste;
use std::sync::Arc;

// A marker is the call type's own name only for functions that set it in litellm_params.
enum AsyncMarker {
    Named,
    Absent,
}

macro_rules! routes {
 ($($route:ident : $($marker:ident { $($name:literal),+ $(,)? })+ ; )+) => {
    paste! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum RouterCallType { $($($([<$name:camel>],)+)+)+ }
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum CallRoute { $($route,)+ }
        impl RouterCallType {
            pub const ALL: &'static [Self] = &[$($($(Self::[<$name:camel>],)+)+)+];
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $($($(Self::[<$name:camel>] => $name,)+)+)+ }
            }
            pub fn from_name(name: &str) -> Result<Self, GenericError> {
                match name {
                    $($($($name => Ok(Self::[<$name:camel>]),)+)+)+
                    other => Err(GenericError::UnknownCallType(other.to_owned())),
                }
            }
            #[must_use]
            pub const fn async_flag(self) -> Option<&'static str> {
                let marker = match self {
                    $($($(Self::[<$name:camel>])|+ => AsyncMarker::$marker,)+)+
                };
                match marker {
                    AsyncMarker::Named => Some(self.as_str()),
                    AsyncMarker::Absent => None,
                }
            }
        }
        #[must_use]
        pub const fn route_for(call_type: RouterCallType) -> CallRoute {
            match call_type { $($($(RouterCallType::[<$name:camel>])|+)|+ => CallRoute::$route,)+ }
        }
    }
 };
}
routes! {
    SyncGeneric: Absent {
        "responses", "generate_content", "generate_content_stream", "ocr", "search", "decisions",
        "systemone", "video_generation", "video_list", "video_status", "video_content",
        "video_remix", "create_container", "list_containers", "retrieve_container",
        "delete_container",
    };
    SyncVectorStore: Absent {
        "vector_store_search", "vector_store_create", "vector_store_retrieve", "vector_store_list",
        "vector_store_update", "vector_store_delete",
    };
    SyncVectorStoreFile: Absent {
        "vector_store_file_create", "vector_store_file_list", "vector_store_file_retrieve",
        "vector_store_file_content", "vector_store_file_update", "vector_store_file_delete",
    };
    SyncManagedAgent: Absent {
        "create_agent", "list_agents", "get_agent", "delete_agent", "list_agent_versions",
    };
    Assistants: Absent { "assistants" };
    Moderation: Absent { "moderation" };
    Search: Absent { "asearch" };
    VectorStoreFile: Absent {
        "avector_store_file_create", "avector_store_file_list", "avector_store_file_retrieve",
        "avector_store_file_content", "avector_store_file_update", "avector_store_file_delete",
    };
    ResponsesStream: Named { "aresponses" };
    Generic: Absent {
        "acreate_realtime_client_secret", "arealtime_calls",
        "acreate_realtime_transcription_session", "afile_delete", "afile_content",
    };
    Dispatch:
        Absent { "anthropic_messages" }
        Named { "_arealtime" }
        Absent {
            "_aresponses_websocket", "acreate_fine_tuning_job", "acancel_fine_tuning_job",
            "alist_fine_tuning_jobs", "aretrieve_fine_tuning_job", "alist_files", "aimage_edit",
        }
        Named { "agenerate_content", "agenerate_content_stream" }
        Absent {
            "aocr", "adecisions", "asystemone", "avideo_generation", "avideo_list", "avideo_status",
            "avideo_content", "avideo_remix", "avideo_create_character", "avideo_get_character",
            "avideo_edit", "avideo_extension", "acreate_skill", "alist_skills", "aget_skill",
            "adelete_skill",
        };
    Container: Absent {
        "acreate_container", "alist_containers", "aretrieve_container", "adelete_container",
        "aupload_container_file", "alist_container_files", "aretrieve_container_file",
        "adelete_container_file", "aretrieve_container_file_content",
    };
    Passthrough: Named { "allm_passthrough_route" };
    ResponsesById: Absent {
        "aget_responses", "acancel_responses", "acompact_responses", "adelete_responses",
        "alist_input_items",
    };
    VectorStore: Absent {
        "avector_store_search", "avector_store_create", "avector_store_retrieve",
        "avector_store_list", "avector_store_update", "avector_store_delete",
    };
    Interactions: Absent {
        "acreate_interaction", "create_interaction", "aget_interaction", "adelete_interaction",
        "acancel_interaction",
    };
    ManagedAgents: Absent {
        "acreate_agent", "alist_agents", "aget_agent", "adelete_agent", "alist_agent_versions",
    };
    NoRoute: Absent {
        "aadapter_generate_content", "video_create_character", "video_get_character", "video_edit",
        "video_extension", "upload_container_file", "list_container_files",
        "retrieve_container_file", "delete_container_file", "get_interaction", "delete_interaction",
        "cancel_interaction",
    };
}

pub struct RouterCallTypes {
    pub generic: Arc<dyn Engine>,
    pub executors: GenericExecutors,
    pub assistants: Arc<dyn Assistants>,
    pub moderation: Arc<dyn Moderation>,
    pub responses: Arc<dyn Responses>,
    pub search: Arc<dyn Search>,
    pub container: Arc<dyn Container>,
    pub embeddings: Arc<dyn EmbeddingFactory>,
}
