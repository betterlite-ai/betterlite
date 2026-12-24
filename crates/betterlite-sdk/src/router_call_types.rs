pub mod ports;
mod tests;

use crate::router_call_contract::error::GenericError;

macro_rules! routes {
 ($($route:ident { $($kind:ident => $name:literal),+ $(,)? })+) => {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RouterCallType { $($($kind,)+)+ }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CallRoute { $($route,)+ }
    impl RouterCallType {
        pub const ALL: &'static [Self] = &[$($(Self::$kind,)+)+];
        #[must_use]
        pub const fn as_str(self) -> &'static str {
            match self { $($(Self::$kind => $name,)+)+ }
        }
        pub fn from_name(name: &str) -> Result<Self, GenericError> {
            match name {
                $($($name => Ok(Self::$kind),)+)+
                other => Err(GenericError::UnknownCallType(other.to_owned())),
            }
        }
    }
    #[must_use]
    pub const fn route_for(call_type: RouterCallType) -> CallRoute {
        match call_type { $($(RouterCallType::$kind)|+ => CallRoute::$route,)+ }
    }
 };
}
routes! {
    SyncGeneric {
        Responses => "responses",
        GenerateContent => "generate_content",
        GenerateContentStream => "generate_content_stream",
        Ocr => "ocr",
        Search => "search",
        Decisions => "decisions",
        Systemone => "systemone",
        VideoGeneration => "video_generation",
        VideoList => "video_list",
        VideoStatus => "video_status",
        VideoContent => "video_content",
        VideoRemix => "video_remix",
        CreateContainer => "create_container",
        ListContainers => "list_containers",
        RetrieveContainer => "retrieve_container",
        DeleteContainer => "delete_container",
    }
    SyncVectorStore {
        VectorStoreSearch => "vector_store_search",
        VectorStoreCreate => "vector_store_create",
        VectorStoreRetrieve => "vector_store_retrieve",
        VectorStoreList => "vector_store_list",
        VectorStoreUpdate => "vector_store_update",
        VectorStoreDelete => "vector_store_delete",
    }
    SyncVectorStoreFile {
        VectorStoreFileCreate => "vector_store_file_create",
        VectorStoreFileList => "vector_store_file_list",
        VectorStoreFileRetrieve => "vector_store_file_retrieve",
        VectorStoreFileContent => "vector_store_file_content",
        VectorStoreFileUpdate => "vector_store_file_update",
        VectorStoreFileDelete => "vector_store_file_delete",
    }
    SyncManagedAgent {
        CreateAgent => "create_agent",
        ListAgents => "list_agents",
        GetAgent => "get_agent",
        DeleteAgent => "delete_agent",
        ListAgentVersions => "list_agent_versions",
    }
    Assistants {
        Assistants => "assistants",
    }
    Moderation {
        Moderation => "moderation",
    }
    Search {
        Asearch => "asearch",
    }
    VectorStoreFile {
        AvectorStoreFileCreate => "avector_store_file_create",
        AvectorStoreFileList => "avector_store_file_list",
        AvectorStoreFileRetrieve => "avector_store_file_retrieve",
        AvectorStoreFileContent => "avector_store_file_content",
        AvectorStoreFileUpdate => "avector_store_file_update",
        AvectorStoreFileDelete => "avector_store_file_delete",
    }
    ResponsesStream {
        Aresponses => "aresponses",
    }
    Generic {
        AcreateRealtimeClientSecret => "acreate_realtime_client_secret",
        ArealtimeCalls => "arealtime_calls",
        ATranscriptionSession => "acreate_realtime_transcription_session",
        AfileDelete => "afile_delete",
        AfileContent => "afile_content",
    }
    Dispatch {
        AnthropicMessages => "anthropic_messages",
        Arealtime => "_arealtime",
        AresponsesWebsocket => "_aresponses_websocket",
        AcreateFineTuningJob => "acreate_fine_tuning_job",
        AcancelFineTuningJob => "acancel_fine_tuning_job",
        AlistFineTuningJobs => "alist_fine_tuning_jobs",
        AretrieveFineTuningJob => "aretrieve_fine_tuning_job",
        AlistFiles => "alist_files",
        AimageEdit => "aimage_edit",
        AgenerateContent => "agenerate_content",
        AgenerateContentStream => "agenerate_content_stream",
        Aocr => "aocr",
        Adecisions => "adecisions",
        Asystemone => "asystemone",
        AvideoGeneration => "avideo_generation",
        AvideoList => "avideo_list",
        AvideoStatus => "avideo_status",
        AvideoContent => "avideo_content",
        AvideoRemix => "avideo_remix",
        AvideoCreateCharacter => "avideo_create_character",
        AvideoGetCharacter => "avideo_get_character",
        AvideoEdit => "avideo_edit",
        AvideoExtension => "avideo_extension",
        AcreateSkill => "acreate_skill",
        AlistSkills => "alist_skills",
        AgetSkill => "aget_skill",
        AdeleteSkill => "adelete_skill",
    }
    Container {
        AcreateContainer => "acreate_container",
        AlistContainers => "alist_containers",
        AretrieveContainer => "aretrieve_container",
        AdeleteContainer => "adelete_container",
        AuploadContainerFile => "aupload_container_file",
        AlistContainerFiles => "alist_container_files",
        AretrieveContainerFile => "aretrieve_container_file",
        AdeleteContainerFile => "adelete_container_file",
        AretrieveContainerFileContent => "aretrieve_container_file_content",
    }
    Passthrough {
        AllmPassthroughRoute => "allm_passthrough_route",
    }
    ResponsesById {
        AgetResponses => "aget_responses",
        AcancelResponses => "acancel_responses",
        AcompactResponses => "acompact_responses",
        AdeleteResponses => "adelete_responses",
        AlistInputItems => "alist_input_items",
    }
    VectorStore {
        AvectorStoreSearch => "avector_store_search",
        AvectorStoreCreate => "avector_store_create",
        AvectorStoreRetrieve => "avector_store_retrieve",
        AvectorStoreList => "avector_store_list",
        AvectorStoreUpdate => "avector_store_update",
        AvectorStoreDelete => "avector_store_delete",
    }
    Interactions {
        AcreateInteraction => "acreate_interaction",
        CreateInteraction => "create_interaction",
        AgetInteraction => "aget_interaction",
        AdeleteInteraction => "adelete_interaction",
        AcancelInteraction => "acancel_interaction",
    }
    ManagedAgents {
        AcreateAgent => "acreate_agent",
        AlistAgents => "alist_agents",
        AgetAgent => "aget_agent",
        AdeleteAgent => "adelete_agent",
        AlistAgentVersions => "alist_agent_versions",
    }
    NoRoute {
        AadapterGenerateContent => "aadapter_generate_content",
        VideoCreateCharacter => "video_create_character",
        VideoGetCharacter => "video_get_character",
        VideoEdit => "video_edit",
        VideoExtension => "video_extension",
        UploadContainerFile => "upload_container_file",
        ListContainerFiles => "list_container_files",
        RetrieveContainerFile => "retrieve_container_file",
        DeleteContainerFile => "delete_container_file",
        GetInteraction => "get_interaction",
        DeleteInteraction => "delete_interaction",
        CancelInteraction => "cancel_interaction",
    }
}

use self::ports::{Assistants, Container, EmbeddingFactory, Engine, Moderation, Responses, Search};
use crate::router_call_contract::executors::GenericExecutors;
use std::sync::Arc;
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

mod calls;
