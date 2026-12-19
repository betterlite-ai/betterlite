use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::realtime_ephemeral_ids::prepare::{
    SessionGrantRequest, SessionModelGrant,
};
use betterlite_error::proxy_exception::ProxyException;

use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::key_context::errors::model_exception;

static EMPTY_ALIASES: BTreeMap<String, String> = BTreeMap::new();
static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

// B886's can_key_call_resolved_model over the rule the auth stage installed, or over the route's own key
pub(crate) struct RouteGrants<'request> {
    pub(crate) rule: Option<&'request EntityModelRule>,
    pub(crate) token: Option<&'request UserAPIKeyAuth>,
    pub(crate) max_recurse_depth: i64,
}

impl RouteGrants<'_> {
    pub(crate) async fn authorize_model(&self, model: &str) -> Result<(), Box<ProxyException>> {
        let context = ModelAccessContext {
            view: self.rule.and_then(|rule| rule.view.as_deref()),
            global_model_aliases: self
                .rule
                .map_or(&EMPTY_ALIASES, |rule| &rule.global_model_aliases),
            compaction: None,
            provider: self
                .rule
                .and_then(|rule| rule.provider.as_deref())
                .unwrap_or(&UNRESOLVED_PROVIDER),
            max_recurse_depth: self.max_recurse_depth,
        };
        let admission = self.rule.map(|rule| rule.member_checks.admission(&context));
        let deps = ResolvedDeps {
            teams: self.rule.and_then(|rule| rule.teams.as_deref()),
            projects: self.rule.and_then(|rule| rule.projects.as_deref()),
            admission: admission.as_ref(),
            now: self.rule.map_or(0.0_f64, |rule| (rule.now)()),
        };
        let token = self.rule.map_or(self.token, |rule| rule.key.as_ref());
        let Some(caller_key) = token else {
            return Ok(());
        };
        can_key_call_resolved_model(
            &RequestedModels::One(model.to_owned()),
            caller_key,
            &context,
            &deps,
        )
        .await
        .map_err(|error| Box::new(model_exception(&ModelAccessError::Authorize(error))))
    }
}

#[async_trait]
impl<Router: Sync> SessionModelGrant<Router> for RouteGrants<'_> {
    type Error = Box<ProxyException>;

    async fn authorize(
        &self,
        request: &SessionGrantRequest<'_, Router>,
    ) -> Result<(), Box<ProxyException>> {
        self.authorize_model(request.model).await
    }
}
