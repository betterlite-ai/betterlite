use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::pre_call::key::PreCallKey;

// The content route builds data from the path id alone, so the pre-call step reads no key fields
#[derive(Debug, Default)]
pub(crate) struct ContentKey;

impl PreCallKey for ContentKey {
    fn team_id(&self) -> Option<&str> {
        None
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        None
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        None
    }
}
