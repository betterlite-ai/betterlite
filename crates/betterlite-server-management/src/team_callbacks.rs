pub mod add;
pub mod cipher;
pub mod delete;
pub mod error;
mod metadata;
pub mod store;

mod tests;

use betterlite_logging::callback_config::FeatureFlags;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::team_callback_policy::audit::TeamCallbackAudit;
use crate::team_fields::rows::TeamObjectCache;

// Everything add_team_callbacks and delete_team_callback read after the database check; the route owns the HTTP shape.
pub struct TeamCallbackDeps<'deps> {
    pub store: Option<&'deps dyn store::TeamCallbackStore>,
    pub access: &'deps TeamAccess,
    pub cipher: &'deps dyn cipher::CallbackVarsCipher,
    pub cache: &'deps dyn TeamObjectCache,
    pub audit: &'deps TeamCallbackAudit,
    pub flags: FeatureFlags,
    pub caller: &'deps TeamCaller,
    pub identity: &'deps CallerIdentity,
    pub litellm_changed_by: Option<&'deps str>,
}
