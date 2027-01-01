use super::{Arc, Error, PATH, PreviewError, ServerState, UserAPIKeyAuth};
use crate::routing::auto_router_preview::policy;
use crate::{
    auth::auth_admission::rule::AuthAdmissionRule,
    proxy_router::router::ProxyRouter,
    routes::team_create::engine::fresh_cipher,
    state::{central_auth_checks::fetches::now, jwt_provisioning::build::build},
};
use axum::http::request::Parts;
use betterlite_auth::{
    auth_admission::input::CommonChecksRun, auth_key_budgets::Admission,
    auth_limit_inputs::account::account_limits, auth_model_patterns::decision::ModelAccessContext,
    entity_model_access::resolved::ResolvedDeps, resolved_key::auth::AuthInput,
};
use betterlite_config::sections::budget_primitives::parse_throttle_pct;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_server_base::router_dependencies::{
    StrategyRouterDependencyRole::{Classifier, Embedding, Evaluation},
    dependencies::strategy_router_dependencies,
};
use betterlite_server_inference::auto_router_access::AutoRouterServices;
use betterlite_server_inference::auto_router_preview::{Request, saved::resolve};
use betterlite_server_inference::router_preview_validation::{
    Access,
    calls::{authorize_calls, authorize_member},
};
use betterlite_server_management::member_router_writes::{
    caller::MemberRouterCaller,
    dependencies::{MemberCatalog, MemberRouterServices},
    error::MemberRouterError,
};

pub(super) struct Source<'call> {
    pub state: &'call Arc<ServerState>,
    pub key: &'call UserAPIKeyAuth,
    pub parts: Parts,
}

impl Source<'_> {
    pub(super) async fn actor(
        &self,
        request: &mut Request,
        access: Access,
        router: &ProxyRouter,
    ) -> Result<UserAPIKeyAuth, Error> {
        let body = &mut request.body;
        let proxy = JsonObject::from([("body".to_owned(), Json::Null)]);
        body.insert("metadata".to_owned(), Json::Object(JsonObject::new()));
        body.insert("proxy_server_request".to_owned(), Json::Object(proxy));
        let ports = build(self.state).map_err(|_error| PreviewError::NoAccess)?;
        let shared = &ports.central.collaborators;
        let models = ModelAccessContext {
            view: Some(shared.view.as_ref()),
            global_model_aliases: &shared.global_model_aliases,
            provider: shared.provider.as_ref(),
            compaction: None,
            max_recurse_depth: self.state.auth_model_patterns.max_recurse_depth,
        };
        let indexes = router.indexes_snapshot();
        let dependencies = MemberRouterServices {
            objects: None,
            admission: &shared.teams.admission(&models),
            catalog: MemberCatalog {
                catalog: &router.catalog_snapshot(),
                model_group_alias: &indexes.aliases,
                routing_groups: &indexes.routing_groups,
                inferred_provider: router.inferred.as_ref(),
            },
            lookup: Some(&ports.teams),
            cipher: &fresh_cipher(&self.state.config.general_settings.cipher),
        };
        let services = AutoRouterServices {
            teams: &ports.teams,
            memberships: &ports.memberships,
            organizations: &ports.central.org,
            dependencies: &dependencies,
            now: now(),
        };
        Box::pin(self.check(request, access, &services, &models)).await
    }

    async fn check(
        &self,
        request: &mut Request,
        access: Access,
        services: &AutoRouterServices<'_>,
        models: &ModelAccessContext<'_>,
    ) -> Result<UserAPIKeyAuth, Error> {
        let team = services.dependencies.admission;
        let deps = ResolvedDeps {
            teams: Some(services.teams),
            projects: Some(services.organizations),
            admission: Some(team),
            now: services.now,
        };
        let catalog = &services.dependencies.catalog;
        Box::pin(resolve(request, self.key, catalog, models, &deps)).await?;
        policy(request)?;
        let config = request.fields();
        let mut actor = if let Access::Member(row) = access {
            let default = request.default_model.as_deref();
            let scoped = authorize_member(&config, default, self.key, &row, services);
            let mut member = self.with_key(Box::pin(scoped).await?)?;
            self.admit_member(&mut member, request).await?;
            member
        } else {
            self.key.clone()
        };
        let settings = &self.state.auth_key_validation;
        let budget = Admission {
            reader: team.reader,
            alerts: team.member_alerts,
            durations: team.durations,
            global_alert_emails: settings.global_alert_emails.as_ref(),
            alert_fraction: settings.alert_fraction,
            throttle_pct: settings.overrides.current(
                "budget_exceeded_throttle_percentage",
                &settings.throttle_pct,
                |value| parse_throttle_pct(value, &settings.environment),
            ),
            now: team.now,
            user_email: None,
        };
        let calls = authorize_calls(&config, &mut actor, models, &deps, &budget);
        Box::pin(calls).await?;
        Ok(actor)
    }

    async fn admit_member(
        &self,
        actor: &mut UserAPIKeyAuth,
        request: &mut Request,
    ) -> Result<(), Error> {
        let models = strategy_router_dependencies(&request.parameters());
        let mut roles = models.iter().map(|model| model.role);
        if !roles.any(|role| matches!(role, Classifier | Embedding | Evaluation)) {
            return Ok(());
        }
        let installed = self.parts.extensions.get::<Arc<AuthAdmissionRule>>();
        let rule = installed.ok_or(PreviewError::NoAccess)?;
        let checks = CommonChecksRun {
            token: actor,
            route: PATH,
            method: Some("POST"),
            headers: &self.parts.headers,
            query: &JsonObject::new(),
            body: &mut request.body,
            force_virtual_key_checks: false,
        };
        rule.checks.run(checks).await.map_err(Error::Central)
    }

    fn with_key(&self, mut actor: UserAPIKeyAuth) -> Result<UserAPIKeyAuth, PreviewError> {
        if let Some(hash) = account_limits(self.key).hashed_api_key {
            let mut fields = MemberRouterCaller::read(&actor)?.fields;
            fields.retain(|_, value| !matches!(value, JsonData::Null));
            fields.insert("api_key".to_owned(), JsonData::String(hash.to_owned()));
            actor = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
                .map_err(MemberRouterError::Caller)?;
        }
        Ok(actor)
    }
}
