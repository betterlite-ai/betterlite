use std::sync::Arc;

use super::{BaseLogger, CatalogError, CatalogInputs};
use crate::callback_logger::CallbackLogger;

// the prompt manager overrides no log event, and the server's prompt factory serves its prompts
pub fn build(_inputs: &CatalogInputs) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    Ok(Arc::new(BaseLogger {
        name: "dotprompt".to_owned(),
    }))
}
