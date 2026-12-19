use std::future::ready;
use std::sync::{Arc, Mutex};

use betterlite_db::table_ops::{ConfigParamInvalidator, InvalidateFuture};

use crate::coordination_redis_routes::invalidation::{
    ConfigParamInvalidation, GeneralSettingsInvalidation as _,
};
use crate::coordination_redis_routes::settings::GENERAL_SETTINGS_PARAM;

struct RecordingInvalidator {
    seen: Mutex<Vec<String>>,
}

impl ConfigParamInvalidator for RecordingInvalidator {
    fn invalidate_param<'call>(&'call self, param_name: &'call str) -> InvalidateFuture<'call> {
        self.seen.lock().unwrap().push(param_name.to_owned());
        Box::pin(ready(()))
    }
}

#[tokio::test]
async fn the_config_param_invalidator_receives_the_general_settings_name() {
    let invalidator = Arc::new(RecordingInvalidator {
        seen: Mutex::new(Vec::new()),
    });
    let invalidation = ConfigParamInvalidation {
        invalidator: Arc::<RecordingInvalidator>::clone(&invalidator),
    };
    invalidation.invalidate().await.unwrap();
    assert_eq!(
        invalidator.seen.lock().unwrap().clone(),
        vec![GENERAL_SETTINGS_PARAM.to_owned()]
    );
}
