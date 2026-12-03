use crate::server_record::MCPServer;
use crate::server_record::binding::BindingMode;
use betterlite_db::oauth_token_resolution::ports::TokenServer;

impl TokenServer for MCPServer {
    fn server_id(&self) -> &str {
        &self.fields.server_id
    }
    fn effective_token_url(&self) -> Option<&str> {
        self.effective_token_url()
    }
    fn binding_enforced(&self) -> bool {
        self.fields
            .oauth_identity_binding
            .as_ref()
            .is_some_and(|binding| binding.mode == BindingMode::Enforce)
    }
}
