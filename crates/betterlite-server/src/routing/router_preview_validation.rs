use betterlite_server_inference::router_preview_validation::{
    error::PreviewError, parse, validate,
};

mod tests;

pub fn preview_config(bytes: &[u8]) -> Result<(), PreviewError> {
    let request = parse(bytes)?;
    if let Some(config) = request.complexity_router_config {
        let _verdict = validate(config);
    }
    Ok(())
}
