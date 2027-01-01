use std::sync::Arc;

use super::{BaseLogger, CatalogError, CatalogInputs};
use crate::callback_logger::CallbackLogger;

mod tests;

// the exporter overrides no log event: its export job finds this logger by name and reads the spend rows itself
pub fn build(_inputs: &CatalogInputs) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    Ok(Arc::new(BaseLogger {
        name: "cloudzero".to_owned(),
    }))
}
