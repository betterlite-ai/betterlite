pub(crate) mod discovery;
pub(crate) mod invitations;
pub mod memory_sso;
pub mod onboarding;
mod tests;
pub mod workflows;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;
use betterlite_server_management::ui_discovery::{self, UiDiscovery};

use self::discovery::discovery_inputs;
use crate::invitation_routes::state::InvitationRouteState;
use crate::invitation_routes::{self, LoginPageState};
use crate::login_form::LoginForm;
use crate::state::ServerState;

pub(crate) const QUEUE_CHAT: &str = "/queue/chat/completions";
pub(crate) const KEYED_PATHS: [&str; 5] = [
    "/invitation/new",
    "/invitation/info",
    "/invitation/update",
    "/invitation/delete",
    QUEUE_CHAT,
];

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let protected = invitation_routes::routes(InvitationRouteState {
        invitations: invitations::database(state),
        queue: invitations::queue(state),
    });
    let with_invitations = router.merge(protected);
    let with_memory = memory_sso::mount(with_invitations, state);
    workflows::mount(with_memory, state)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let inputs = discovery_inputs(&state.config);
    let login = LoginPageState {
        form: LoginForm::from_settings(&state.config.sections.login_form),
        hide_default_credentials_hint: inputs.hide_default_credentials_hint,
    };
    let discovery = Arc::new(UiDiscovery::new(inputs));
    router
        .merge(ui_discovery::routes(discovery))
        .merge(invitation_routes::public_routes(login))
        .merge(onboarding::routes(state))
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}
