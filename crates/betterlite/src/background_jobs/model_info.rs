use std::sync::Arc;

use betterlite_config::sections::settings::{JsonValue, SettingsStore};

use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{Clock, JobFn, ProxyScheduler, SchedulerError, SchedulerState};

use super::MODEL_INFO_REFRESH_JOB_ID;
use super::error::BackgroundJobError;

pub struct ModelInfoRefreshInputs {
    pub clock: Arc<dyn Clock>,
    pub defaults: JobDefaults,
    pub general_settings: SettingsStore,
    pub refresh: JobFn,
}

// Which scheduler holds refresh_model_info; shutdown removes the job and stops only the private one.
pub enum ModelInfoRefresh {
    Disabled,
    Proxy,
    Private(ProxyScheduler),
}

impl ModelInfoRefresh {
    pub fn shutdown(
        &mut self,
        scheduler: Option<&mut ProxyScheduler>,
    ) -> Result<(), SchedulerError> {
        match self {
            Self::Disabled => Ok(()),
            Self::Proxy => {
                let Some(proxy) = scheduler else {
                    return Ok(());
                };
                if proxy.state() == SchedulerState::Running
                    && proxy.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some()
                {
                    proxy.remove_job(MODEL_INFO_REFRESH_JOB_ID)?;
                }
                Ok(())
            }
            Self::Private(private) => {
                if private.state() != SchedulerState::Running {
                    return Ok(());
                }
                if private.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some() {
                    private.remove_job(MODEL_INFO_REFRESH_JOB_ID)?;
                }
                private.shutdown();
                Ok(())
            }
        }
    }
}

// `disable_model_info_refresh` disables the job only when it is exactly true.
pub(super) fn disabled(settings: &SettingsStore) -> Result<bool, BackgroundJobError> {
    match settings.get("disable_model_info_refresh") {
        None | Some(JsonValue::Null) => Ok(false),
        Some(JsonValue::Bool(flag)) => Ok(*flag),
        Some(
            JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => Err(BackgroundJobError::InvalidSetting {
            name: "disable_model_info_refresh".to_owned(),
        }),
    }
}
