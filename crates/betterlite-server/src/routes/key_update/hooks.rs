use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_policy_fields::hooks::KeyHooks;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::{HookSlot, LoadedHook};

use super::support::failure;
use crate::state::ServerState;

pub(in crate::routes) struct LoadedHooks {
    pub(in crate::routes) hooks: KeyHooks,
    pub(in crate::routes) error: Option<CaughtFailure>,
}

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) async fn load_hooks(
    state: &ServerState,
    python: &PythonHooks,
) -> LoadedHooks {
    let settings = &state.config.sections.key_policy_fields;
    let generate_result = load_slot(
        python,
        HookSlot::CustomKeyGenerate,
        settings.generate_hook.as_deref(),
    )
    .await;
    let update_result = load_slot(
        python,
        HookSlot::CustomKeyUpdate,
        settings.update_hook.as_deref(),
    )
    .await;
    let policy_result = load_slot(
        python,
        HookSlot::CustomKeyPolicy,
        settings.policy_hook.as_deref(),
    )
    .await;
    match (generate_result, update_result, policy_result) {
        (Ok(generate), Ok(update), Ok(policy)) => LoadedHooks {
            hooks: KeyHooks {
                generate,
                update,
                policy,
            },
            error: None,
        },
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => LoadedHooks {
            hooks: KeyHooks::default(),
            error: Some(error),
        },
    }
}

#[cfg_attr(test, mutants::skip)]
async fn load_slot(
    python: &PythonHooks,
    slot: HookSlot,
    value: Option<&str>,
) -> Result<Option<LoadedHook>, CaughtFailure> {
    let Some(configured) = value else {
        return Ok(None);
    };
    python
        .load_hook(slot, configured)
        .await
        .map(Some)
        .map_err(|error| failure(error.to_string()))
}
