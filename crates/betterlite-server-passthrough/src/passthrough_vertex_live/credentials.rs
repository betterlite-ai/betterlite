use std::sync::{Arc, PoisonError, RwLock};

use tokio::runtime::Handle;

use super::VertexLiveArgs;
use super::error::VertexLiveError;
use crate::pass_through_credentials::vertex::vertex_config_from;
use crate::pass_through_credentials::{PassthroughEndpointRouter, VertexPassThroughCredentials};

// LiteLLM's _resolve_vertex_live_credentials: a keyed record with a project, the router deployments, a projectless record, then the env defaults
pub async fn resolve_live_credentials(
    router: &RwLock<PassthroughEndpointRouter>,
    args: &VertexLiveArgs,
) -> Result<Option<VertexPassThroughCredentials>, VertexLiveError> {
    let project = args.vertex_project.as_deref();
    let location = args.vertex_location.as_deref();
    let secrets = {
        let reader = router.read().unwrap_or_else(PoisonError::into_inner);
        let keyed = reader.get_vertex_credentials(project, location);
        if keyed
            .as_ref()
            .is_some_and(|record| record.vertex_project.is_some())
        {
            return Ok(keyed);
        }
        if let Some(found) = reader
            .vertex_deployment_credentials(args.model.as_deref())
            .or(keyed)
        {
            return Ok(Some(found));
        }
        reader.secrets.clone()
    };
    let environment = secrets.environment.lock().await.clone();
    let lookup = Arc::clone(&secrets.lookup);
    // set_default_vertex_config() with no argument reads the DEFAULT_VERTEXAI_* secrets, which may block
    let defaults = Handle::current()
        .spawn_blocking(move || vertex_config_from(None, &environment, &lookup))
        .await
        .map_err(|source| VertexLiveError::DefaultTask(Box::new(source)))?
        .map_err(|source| VertexLiveError::DefaultConfig(Box::new(source)))?;
    let mut writer = router.write().unwrap_or_else(PoisonError::into_inner);
    writer.set_default_vertex_config(defaults);
    Ok(writer.get_vertex_credentials(project, location))
}
