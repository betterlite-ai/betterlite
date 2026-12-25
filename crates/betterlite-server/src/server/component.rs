use super::filter::ComponentRoutes;
use super::inputs::ServerInputs;
use super::{ServerError, bind, launch, prepare};

// a component binary owns only its CLI defaults, its path lists and main; it serves inside the lifespan's runtime
pub async fn serve_component(
    inputs: ServerInputs,
    routes: ComponentRoutes,
) -> Result<(), ServerError> {
    let prepared = prepare(inputs).await?;
    let listener = bind(&prepared.host, prepared.port).await?;
    Box::pin(launch(prepared, listener, Some(routes))).await
}
