use betterlite_core::api::managed_file_routes::provider::Provider;
use betterlite_error::proxy_exception::ProxyException;

pub(crate) fn validate(
    path: Option<&str>,
    model_provider: Option<&str>,
) -> Result<(), Box<ProxyException>> {
    let selected = model_provider
        .map(Provider::Model)
        .or_else(|| path.map(Provider::Path));
    if let Some(provider) = selected {
        provider.validate().map_err(|error| error.exception())?;
    }
    Ok(())
}
