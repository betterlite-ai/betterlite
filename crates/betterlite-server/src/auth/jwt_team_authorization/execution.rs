use super::rule::Work;
use crate::auth::auth_identity::AuthContext;
use betterlite_auth::auth_identity::records::{
    EndUserIdentity, OrganizationIdentity, TeamIdentity, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{Role, TeamRole};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::jwt_provisioning::objects::ObjectReads;
use betterlite_auth::jwt_provisioning::sync::SyncContext;
use betterlite_auth::jwt_team_authorization::error::AuthorizationError;
use betterlite_auth::jwt_team_authorization::{Authorization, Dependencies, authorize};
use betterlite_auth::jwt_team_selection::candidates::CandidateContext;

pub(crate) async fn authorize_work(work: &Work) -> Result<Authorization, AuthorizationError> {
    let services = &work.services;
    let rules = &services.models;
    let models = ModelAccessContext {
        view: rules.view.as_deref(),
        global_model_aliases: &rules.global_model_aliases,
        compaction: None,
        provider: rules
            .provider
            .as_deref()
            .unwrap_or(&UnresolvedProviderInference),
        max_recurse_depth: work.max_recurse_depth,
    };
    execute(work, &models).await
}

async fn execute(
    work: &Work,
    models: &ModelAccessContext<'_>,
) -> Result<Authorization, AuthorizationError> {
    let services = &work.services;
    let identity = &services.identity;
    let deps = Dependencies {
        settings: &work.settings,
        policy: work.policy,
        claim_settings: &work.identity.claim_settings,
        trusted_issuers: &work.identity.trusted_issuers,
        candidates: CandidateContext {
            lookup: &services.lookup,
            registry: &services.registry,
            models,
        },
        memberships: &services.memberships,
        reads: ObjectReads {
            orgs: identity.orgs.as_ref(),
            identity: identity.identity.as_ref(),
            end_users: identity.end_users.as_ref(),
        },
        sync: SyncContext {
            settings: &work.settings,
            database_connected: identity.database_connected,
            writes: identity.writes.as_ref(),
            cache: identity.cache.as_ref(),
        },
        managed: services.managed.as_ref(),
    };
    authorize(&work.identity.input, &work.request, &deps).await
}

pub(super) fn project(context: &AuthContext, authorized: &Authorization) -> AuthContext {
    let mut resolved = context.clone();
    resolved.principal.user =
        authorized
            .objects
            .effective_user_id
            .as_ref()
            .map(|id| UserIdentity {
                id: id.clone(),
                external_id: None,
                user_name: None,
                email: authorized.user_email.clone(),
                display_name: None,
            });
    project_tenant(&mut resolved, authorized);
    resolved
}

fn project_tenant(resolved: &mut AuthContext, authorized: &Authorization) {
    resolved.principal.teams = authorized
        .team
        .team_id
        .iter()
        .map(|id| TeamIdentity {
            id: id.clone(),
            name: authorized
                .team
                .team
                .as_ref()
                .and_then(|team| team.fields.base.team_alias.clone()),
            role: TeamRole::Member,
        })
        .collect();
    resolved.principal.organization = authorized.org_id.as_ref().map(|id| OrganizationIdentity {
        id: id.clone(),
        name: None,
    });
    resolved.principal.end_user = authorized
        .end_user_id
        .as_ref()
        .map(|id| EndUserIdentity { id: id.clone() });
    resolved
        .principal
        .roles
        .retain(|role| *role != Role::PlatformAdmin);
    if authorized.is_proxy_admin {
        resolved.principal.roles.push(Role::PlatformAdmin);
    }
}
