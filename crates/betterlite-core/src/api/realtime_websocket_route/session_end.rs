use crate::api::realtime_websocket_route::SessionReleases;

// the two keys the session's logging object recorded, read truthy as LiteLLM's finally reads them
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionLogged {
    pub success: bool,
    pub failure: bool,
}

// a logged success settled both resources and a logged failure released the slot, so finally frees only what is left
pub async fn release_after_session<Releases>(
    releases: &Releases,
    logged: SessionLogged,
) -> Result<(), Releases::Error>
where
    Releases: SessionReleases + ?Sized,
{
    if logged.success {
        return Ok(());
    }
    releases.release_budget().await?;
    if !logged.failure {
        releases.release_parallel().await?;
    }
    Ok(())
}
