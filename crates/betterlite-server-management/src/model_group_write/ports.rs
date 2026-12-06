use std::collections::BTreeSet;
use std::future::Future;

use betterlite_server_base::route_read_through::ModelReadThrough;

use crate::model_group_data::discovery::missing_after_read_through;
use crate::model_group_data::errors::GroupDataError;
use crate::model_group_data::ports::ModelNameSource;
use crate::model_reload::cache::ReconcileOutcome;

// live_model_ids_snapshot and clear_cache: the two reload calls every write phase makes after its database changes.
pub trait GroupReload: Send + Sync {
    fn live_model_ids(&self) -> BTreeSet<String>;
    fn clear_cache(&self) -> impl Future<Output = ReconcileOutcome> + Send;
}

// The live router names and the read-through that may install a missing name, as validate_models_exist and _missing_models_after_read_through read them.
#[derive(Clone, Copy)]
pub struct NameCheck<'check> {
    pub source: Option<&'check dyn ModelNameSource>,
    pub read_through: Option<&'check dyn ModelReadThrough>,
}

impl NameCheck<'_> {
    // _missing_models_after_read_through: with no router installed every requested name starts missing, and the retry still reports all of them.
    pub(crate) async fn missing(
        &self,
        model_names: &[String],
    ) -> Result<Vec<String>, GroupDataError> {
        let no_router = NoModelNames;
        let source: &dyn ModelNameSource = match self.source {
            Some(source) => source,
            None => &no_router,
        };
        missing_after_read_through(model_names, source, self.read_through).await
    }
}

// An absent llm_router: validate_models_exist reports every requested name as missing.
struct NoModelNames;

impl ModelNameSource for NoModelNames {
    // validate_models_exist reads an empty or non-matching served list exactly like no router: every requested name missing
    #[cfg_attr(test, mutants::skip)]
    fn model_names(&self) -> Result<Option<Vec<String>>, GroupDataError> {
        Ok(None)
    }
}
