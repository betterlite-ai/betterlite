use super::policy::ProviderResult;
use super::{BrowserSession, SessionError};
use crate::python_hooks::deadline::HOOK_DEADLINE;
use crate::python_hooks::slots::{HookSlot, LoadedHook};
use crate::python_hooks::{HooksError, PythonHooks};
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_user_sync::values::SsoUserDefinedValues;
use betterlite_auth::sso_types::identity::ParsedOpenIdResult;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_pyhost::call_error::CallError;
use betterlite_pyhost::json_values::{ValueError, from_object, to_object};
use pyo3::types::{PyAnyMethods as _, PyDict};
use pyo3::{Py, PyAny, PyErr, PyResult};
use std::collections::BTreeMap;
use std::fmt;
use thiserror::Error;

pub struct CustomSso(LoadedHook);

#[derive(Error)]
pub enum HookError {
    #[error("general_settings.custom_sso must name a callable")]
    InvalidSetting,
    #[error("the SSO hook could not be loaded")]
    Load(#[source] Box<HooksError>),
    #[error("custom_sso must be an async function")]
    Synchronous,
    #[error("the SSO hook could not run")]
    Call(#[from] CallError),
    #[error("the SSO hook argument is invalid")]
    Argument(#[from] PyErr),
    #[error("the SSO hook returned an unsupported value")]
    Result(#[from] ValueError),
    #[error("the SSO hook data is invalid")]
    Data(#[from] serde_json::Error),
}

// Python exception messages and tracebacks may repeat the provider's raw claims.
impl fmt::Debug for HookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub(crate) async fn user_defined_values<E>(
    browser: &BrowserSession<'_, E>,
    result: ProviderResult<'_>,
    parsed: &ParsedOpenIdResult,
) -> Result<Option<SsoUserDefinedValues>, SessionError>
where
    E: InteractiveEnroller + Sync,
{
    match browser.hook {
        Some(hook) => hook.call(result).await.map_err(SessionError::Hook),
        None => browser.defaults(parsed),
    }
}

impl CustomSso {
    pub async fn load(
        hooks: &PythonHooks,
        general: &SettingsStore,
    ) -> Result<Option<Self>, HookError> {
        let Some(value) = general
            .get("custom_sso")
            .filter(|setting| !setting.is_null())
        else {
            return Ok(None);
        };
        let configured = value.as_str().ok_or(HookError::InvalidSetting)?;
        let hook = hooks
            .load_hook(HookSlot::CustomSso, configured)
            .await
            .map_err(|error| HookError::Load(Box::new(error)))?;
        Ok(Some(Self(hook)))
    }

    pub(super) async fn call(
        &self,
        result: ProviderResult<'_>,
    ) -> Result<Option<SsoUserDefinedValues>, HookError> {
        let hook = &self.0;
        let function = hook.object.loaded.handle(&hook.host)?;
        let asynchronous = hook.host.attach(|py| {
            py.import("inspect")?
                .call_method1("iscoroutinefunction", (function.object.bind(py),))?
                .is_truthy()
        })?;
        if !asynchronous {
            return Err(HookError::Synchronous);
        }
        let argument = self.argument(result)?;
        let returned = function
            .call_raw(
                &hook.host,
                &hook.tracker,
                HOOK_DEADLINE,
                vec![argument],
                BTreeMap::new(),
            )
            .await?;
        let data = hook.host.attach(|py| from_object(returned.bind(py)))?;
        Ok(serde_json::from_value(data)?)
    }

    fn argument(&self, result: ProviderResult<'_>) -> Result<Py<PyAny>, HookError> {
        let data = match result {
            ProviderResult::Mapping(mapping) => serde_json::to_value(mapping)?,
            ProviderResult::Plain(_) | ProviderResult::Custom(_) | ProviderResult::Absent => {
                serde_json::to_value(result.attributes())?
            }
        };
        let argument = self.0.host.attach(|py| -> PyResult<_> {
            let value = to_object(py, &data)?;
            if result.attributes().is_none() {
                return Ok(value.unbind());
            }
            let namespace = py.import("types")?.getattr("SimpleNamespace")?;
            Ok(namespace.call((), Some(value.cast::<PyDict>()?))?.unbind())
        })?;
        Ok(argument)
    }
}
