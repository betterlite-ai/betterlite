use crate::outbound_credentials::collaborators::{
    BoxFuture, OAuthToken, OAuthTokenStore, TokenStoreUnavailable,
};

pub(super) struct PresentedToken {
    pub(super) token: OAuthToken,
}

impl OAuthTokenStore for PresentedToken {
    fn fetch<'store>(
        &'store self,
        _user_id: &'store str,
        _server_id: &'store str,
    ) -> BoxFuture<'store, Result<Option<OAuthToken>, TokenStoreUnavailable>> {
        Box::pin(async { Ok(Some(self.token.clone())) })
    }
}
