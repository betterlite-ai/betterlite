use std::collections::BTreeMap;
use std::sync::Arc;

use super::LoggerCatalog;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::resolver::LoggerResolver;
use crate::registry::error::RegistryError;

impl LoggerResolver for LoggerCatalog {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        self.resolve_logger(name)
    }
}
