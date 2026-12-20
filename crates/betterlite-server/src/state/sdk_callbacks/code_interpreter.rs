use betterlite_logging::registry::error::RegistryError;

use super::BuildInputs;
use super::list::SdkCallbackEntry;

pub fn build(_inputs: &BuildInputs<'_>) -> Result<SdkCallbackEntry, RegistryError> {
    Err(RegistryError::UnavailableAdapter {
        name: "code_interpreter_interception".to_owned(),
    })
}
