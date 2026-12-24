use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_create_list::{ContainerCreateCall, ContainerListCall};
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_router_calls::types::{ContainerReply, ContainerSdkError};

// The SDK functions the container route types reach, behind one seam so the executors run without a provider
#[async_trait]
pub trait ContainerSdk: Send + Sync {
    // B3369's acreate_container
    async fn create(&self, call: ContainerCreateCall) -> Result<JsonValue, ContainerSdkError>;

    // B3369's alist_containers
    async fn list(&self, call: ContainerListCall) -> Result<JsonValue, ContainerSdkError>;

    // B3370's aretrieve_container
    async fn retrieve(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError>;

    // B3370's adelete_container
    async fn delete(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError>;

    // B3368's generated function for the catalog endpoint of that name
    async fn file_call(
        &self,
        endpoint: &str,
        call: ContainerFileCall,
    ) -> Result<ContainerReply, ContainerSdkError>;

    // B3366's explicit alist_container_files from containers/main.py
    async fn list_files(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError>;

    // B3367's explicit aupload_container_file from containers/main.py
    async fn upload_file(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError>;
}
