use betterlite_vertex::token_cache::CredentialCache;

use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::state::ServerState;

pub(crate) fn vertex_credential_cache(state: &ServerState) -> CredentialCache {
    let (clock, executor) = credential_parts(
        &state.config,
        state.executor.as_ref(),
        &state.shared.aws_credentials,
    );
    CredentialCache::new(clock, executor)
}
