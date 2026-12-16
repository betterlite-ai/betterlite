pub mod lookup;
pub mod messages;
mod repository;
pub mod sandbox;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use betterlite_core::api::skills::hook::settings::{HookKwargs, HookSettings};
use betterlite_core::api::skills::wiring::sandbox::{SkillsSandboxAdapter, sandbox_executor};
use betterlite_server_ops::hooks::litellm_skills::SkillsProxyHook;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use self::lookup::SkillsLookup;
use self::messages::MessagesDispatchAdapter;
use self::sandbox::SdkSessions;

pub type SkillsHook =
    SkillsProxyHook<SkillsLookup, (), SkillsSandboxAdapter<SdkSessions>, MessagesDispatchAdapter>;

// LiteLLM installs SkillsInjectionHook with no kwargs, so the default HookSettings apply.
#[must_use]
pub fn skills_hook(state: &Arc<ServerState>) -> Arc<SkillsHook> {
    let settings = HookSettings::from(HookKwargs::default());
    let lookup = SkillsLookup::new(cli_writer_store(state));
    let sandbox = sandbox_executor(&settings, SdkSessions::new(settings.sandbox_timeout));
    let messages = MessagesDispatchAdapter::new(state);
    Arc::new(SkillsProxyHook::new(
        lookup,
        (),
        sandbox,
        messages,
        settings,
    ))
}
