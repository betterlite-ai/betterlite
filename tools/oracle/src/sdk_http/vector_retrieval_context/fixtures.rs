use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    RegisteredEntry, RegisteredGuardrails,
};
use betterlite_server_ops::vector_retrieval_guardrails::Callbacks;
use serde::{Deserialize, Serialize};

use self::masks::Mask;
use super::super::error::SdkHttpError;

mod masks;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Off,
    Mask,
    Block,
    OwnBlock,
}

type Trace = Arc<Mutex<Vec<(String, String)>>>;

pub(super) struct Script {
    trace: Trace,
    entries: Vec<RegisteredEntry>,
}

impl Script {
    pub(super) fn new(mode: Mode) -> Result<Self, SdkHttpError> {
        let trace = Trace::default();
        let mut entries = Vec::new();
        if mode != Mode::Off {
            for name in ["disabled", "mask_a", "mask_b"] {
                let mut base = GuardrailBase::new(GuardrailSettings::default(), true)
                    .map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
                base.settings.guardrail_name = Some(name.to_owned());
                base.settings.event_hook = Some(LitellmParamsMode::One("pre_call".to_owned()));
                base.settings.default_on = name != "disabled";
                base.settings.switches.uses_apply_guardrail_interface =
                    mode != Mode::OwnBlock || name != "mask_b";
                let mask = Mask {
                    base: Arc::new(base),
                    mode,
                    trace: Arc::clone(&trace),
                };
                entries.push(RegisteredEntry(Arc::new(mask)));
            }
        }
        Ok(Self { trace, entries })
    }
    pub(super) fn scans(&self) -> Vec<(String, String)> {
        self.trace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Callbacks for Script {
    fn callbacks(&self) -> impl Future<Output = RegisteredGuardrails> + Send {
        ready(RegisteredGuardrails(self.entries.clone()))
    }
}
