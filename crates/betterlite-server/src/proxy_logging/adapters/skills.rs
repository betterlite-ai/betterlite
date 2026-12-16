mod advisor;
pub mod lookup;
pub mod messages;
mod repository;
mod routing;
pub mod sandbox;
mod tests;

use std::sync::{Arc, Mutex};

use betterlite_core::api::skills::hook::settings::{HookKwargs, HookSettings};
use betterlite_core::api::skills::wiring::sandbox::{SkillsSandboxAdapter, sandbox_executor};
use betterlite_core::skills::sandbox::session::{SdkFailure, SessionError};
use betterlite_pyhost::host::{HostConfig, PythonHost};
use betterlite_server_ops::hooks::litellm_skills::SkillsProxyHook;
use tokio::sync::OnceCell;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::audit_sink::Slot;

use self::advisor::build_ports;
use self::lookup::SkillsLookup;
use self::messages::MessagesDispatchAdapter;
use self::sandbox::{HostInitializer, SdkSessions};

pub type SkillsHook =
    SkillsProxyHook<SkillsLookup, (), SkillsSandboxAdapter<SdkSessions>, MessagesDispatchAdapter>;

fn sandbox_sessions(
    state: &Arc<ServerState>,
    settings: &HookSettings,
    initializer: HostInitializer,
) -> SdkSessions {
    let spawner = Arc::clone(&Slot::parts(state).spawner);
    SdkSessions {
        deadline: settings.sandbox_timeout,
        spawner,
        sessions: OnceCell::const_new(),
        initialization: Mutex::new(None),
        initializer,
    }
}

// LiteLLM installs SkillsInjectionHook with no kwargs, so the default HookSettings apply.
#[must_use]
pub fn skills_hook(state: &Arc<ServerState>) -> Arc<SkillsHook> {
    let settings = HookSettings::from(HookKwargs::default());
    let lookup = SkillsLookup::new(cli_writer_store(state));
    let initializer: HostInitializer = Arc::new(|| {
        PythonHost::start(&HostConfig::default()).map_err(|error| SessionError::Start {
            source: SdkFailure::from(error.to_string()),
        })
    });
    let sandbox = sandbox_executor(&settings, sandbox_sessions(state, &settings, initializer));
    let messages = MessagesDispatchAdapter {
        ports: build_ports(state),
    };
    Arc::new(SkillsProxyHook::new(
        lookup,
        (),
        sandbox,
        messages,
        settings,
    ))
}
