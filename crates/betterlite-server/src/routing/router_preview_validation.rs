use betterlite_server_inference::router_preview_validation::{error::Error, parse, validate};

mod tests;

pub fn preview_config(bytes: &[u8]) -> Result<(), Error> {
    let request = parse(bytes)?;
    if let Some(config) = request.complexity_router_config {
        let _verdict = validate(config);
    }
    Ok(())
}
