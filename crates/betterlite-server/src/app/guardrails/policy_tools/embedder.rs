use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_semantic::{EmbedError, Embedder as _, Vector};
use betterlite_server_guardrails::guardrail_dispatch::semantic::GuardEmbedder;
use futures_util::future::BoxFuture;

use crate::app::inference::router_calls::embedder::RouterEmbedder;

// The semantic guard has no caller of its own, so its embeddings run as LiteLLM's bare UserAPIKeyAuth()
pub(super) struct RouterGuardEmbedder {
    pub(super) router: RouterEmbedder,
    pub(super) caller: UserAPIKeyAuth,
}

impl GuardEmbedder for RouterGuardEmbedder {
    fn embed<'call>(
        &'call self,
        model: &'call str,
        texts: &'call [String],
    ) -> BoxFuture<'call, Result<Vec<Vector>, EmbedError>> {
        Box::pin(async move {
            let embedder = self.router.embedder(model, self.caller.clone());
            embedder.embed(texts).await
        })
    }
}
