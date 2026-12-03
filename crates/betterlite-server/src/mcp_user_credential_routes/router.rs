use axum::Router;
use axum::routing::{get, post};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::UserCredentialRoutesState;
use super::ports::CredentialServerSources;

mod delete_byok;
mod delete_oauth;
mod oauth_status;
mod server_list;
mod store_byok;
mod store_oauth;
mod user_list;

pub(crate) const USER_CREDENTIAL_PATH: &str = "/v1/mcp/server/{server_id}/user-credential";
pub(crate) const OAUTH_CREDENTIAL_PATH: &str = "/v1/mcp/server/{server_id}/oauth-user-credential";
pub(crate) const OAUTH_STATUS_PATH: &str =
    "/v1/mcp/server/{server_id}/oauth-user-credential/status";
pub(crate) const USER_CREDENTIALS_PATH: &str = "/v1/mcp/user-credentials";
pub(crate) const SERVER_CREDENTIALS_PATH: &str = "/v1/mcp/server/{server_id}/user-credentials";

const STORE_BYOK: &str = "store_mcp_user_credential";
const DELETE_BYOK: &str = "delete_mcp_user_credential";
const STORE_OAUTH: &str = "store_mcp_oauth_user_credential";
const DELETE_OAUTH: &str = "delete_mcp_oauth_user_credential";
const OAUTH_STATUS: &str = "get_mcp_oauth_user_credential_status";
const LIST_USER_CREDENTIALS: &str = "list_mcp_user_credentials";
const LIST_SERVER_CREDENTIALS: &str = "list_mcp_server_user_credentials";

// LiteLLM mounts the management router at /v1/mcp only, so these paths carry the whole prefix
pub fn routes<Access, Sources>(state: UserCredentialRoutesState<Access, Sources>) -> Router
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    Router::new()
        .route(
            USER_CREDENTIAL_PATH,
            post(store_byok::store_byok_credential::<Access, Sources>)
                .delete(delete_byok::delete_byok_credential::<Access, Sources>),
        )
        .route(
            OAUTH_CREDENTIAL_PATH,
            post(store_oauth::store_oauth_credential::<Access, Sources>)
                .delete(delete_oauth::delete_oauth_credential::<Access, Sources>),
        )
        .route(
            OAUTH_STATUS_PATH,
            get(oauth_status::oauth_credential_status::<Access, Sources>),
        )
        .route(
            USER_CREDENTIALS_PATH,
            get(user_list::list_user_credentials::<Access, Sources>),
        )
        .route(
            SERVER_CREDENTIALS_PATH,
            get(server_list::list_server_credentials::<Access, Sources>),
        )
        .with_state(state)
}
