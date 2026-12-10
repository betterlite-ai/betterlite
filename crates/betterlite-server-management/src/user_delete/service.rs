use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
// ast-grep-ignore: no-long-names
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use secrecy::ExposeSecret as _;

use crate::bulk_team_removal::caller::RemovalCaller;
use crate::key_events::audit::KeyEventAudit;
use crate::key_events::deleted::create_key_deleted_audit_logs;
use crate::team_member_delete::projection::{MemberAddress, cleanup_members_with_roles};
use crate::user_bulk_delete::invalidation::BatchInvalidation;
use crate::user_bulk_delete::rows::OrganizationGrant;
use crate::user_delete::audit::{UserAudit, UserAuditSubject};
use crate::user_delete::error::{UserDeleteError, UserDeleteRejection, UserKeyAuditError};
use crate::user_delete::session::UserDeleteSession;

pub struct UserDelete<'deps> {
    pub session: &'deps dyn UserDeleteSession,
    pub invalidation: &'deps dyn BatchInvalidation,
    pub jwt: &'deps dyn JwtMappingSource,
    pub audit: &'deps dyn UserAudit,
    pub key_audit: &'deps KeyEventAudit,
}

struct Pass<'entry> {
    admin_org_ids: Option<&'entry BTreeSet<String>>,
    targets: &'entry BTreeMap<String, BTreeSet<String>>,
    caller: &'entry RemovalCaller,
    changed_by: Option<&'entry str>,
}

impl UserDelete<'_> {
    // delete_user: validate and rewrite one target at a time, then the shared rows, then the users
    pub async fn delete_users(
        &self,
        user_ids: Option<&[String]>,
        auth: &UserAPIKeyAuth,
        litellm_changed_by: Option<&str>,
    ) -> Result<u64, UserDeleteError> {
        if !self.session.database_connected() {
            return Err(UserDeleteError::from(UserDeleteRejection::NoDatabase));
        }
        let Some(requested) = user_ids else {
            return Err(UserDeleteError::from(UserDeleteRejection::NoUserIds));
        };
        let caller = RemovalCaller::from_auth(auth)?;
        let admin_org_ids = self.admin_org_ids(&caller).await?;
        let targets = self.target_orgs(admin_org_ids.as_ref(), requested).await?;
        let pass = Pass {
            admin_org_ids: admin_org_ids.as_ref(),
            targets: &targets,
            caller: &caller,
            changed_by: litellm_changed_by,
        };
        for user_id in requested {
            self.delete_target(user_id, &pass).await?;
        }
        self.delete_keys(requested, &caller, litellm_changed_by)
            .await?;
        self.delete_shared_rows(requested).await
    }

    async fn delete_shared_rows(&self, user_ids: &[String]) -> Result<u64, UserDeleteError> {
        self.session.delete_invitations(user_ids).await?;
        self.session.delete_org_memberships(user_ids).await?;
        self.session.delete_team_memberships(user_ids).await?;
        let count = self.session.delete_users(user_ids).await?;
        self.invalidation.evict_and_broadcast(user_ids).await?;
        Ok(count)
    }

    // caller_is_proxy_admin, then caller_admin_org_ids from the caller's ORG_ADMIN memberships
    async fn admin_org_ids(
        &self,
        caller: &RemovalCaller,
    ) -> Result<Option<BTreeSet<String>>, UserDeleteError> {
        if caller.user_role == Some(UserRole::ProxyAdmin) {
            return Ok(None);
        }
        let Some(user_id) = caller.user_id.as_deref() else {
            return Err(UserDeleteError::from(UserDeleteRejection::OnlyAdmins));
        };
        let admin_org_ids: BTreeSet<String> = self
            .session
            .org_admin_org_ids(user_id)
            .await?
            .into_iter()
            .filter(|organization_id| !organization_id.is_empty())
            .collect();
        if admin_org_ids.is_empty() {
            return Err(UserDeleteError::from(UserDeleteRejection::OnlyAdmins));
        }
        Ok(Some(admin_org_ids))
    }

    // target_org_ids_by_user: one membership read per request, only for a caller that needs scoping
    async fn target_orgs(
        &self,
        admin_org_ids: Option<&BTreeSet<String>>,
        user_ids: &[String],
    ) -> Result<BTreeMap<String, BTreeSet<String>>, UserDeleteError> {
        if admin_org_ids.is_none() {
            return Ok(BTreeMap::new());
        }
        let grants = self.session.target_org_memberships(user_ids).await?;
        Ok(group_org_ids(grants))
    }

    // one validated target: audit first, then the roster rewrites, both before any shared row changes
    async fn delete_target(&self, user_id: &str, pass: &Pass<'_>) -> Result<(), UserDeleteError> {
        let Some(user) = self.session.user_by_id(user_id).await? else {
            return Err(UserDeleteError::from(UserDeleteRejection::UserNotFound {
                user_id: user_id.to_owned(),
            }));
        };
        if let Some(admin_org_ids) = pass.admin_org_ids {
            let within_scope = pass.targets.get(user_id).is_some_and(|target_org_ids| {
                !target_org_ids.is_empty() && target_org_ids.is_subset(admin_org_ids)
            });
            if !within_scope {
                return Err(UserDeleteError::from(UserDeleteRejection::OutsideScope {
                    user_id: user_id.to_owned(),
                }));
            }
        }
        if self.audit.enabled() {
            self.audit.schedule_deleted(&UserAuditSubject {
                user: &user,
                caller: &pass.caller.identity(),
                changed_by: pass.changed_by,
            })?;
        }
        self.rewrite_rosters(&user).await
    }

    // _cleanup_members_with_roles over user.teams, writing only the teams that lost a member
    async fn rewrite_rosters(&self, user: &LiteLLMUserTable) -> Result<(), UserDeleteError> {
        let teams = self.session.teams_by_ids(&user.teams).await?;
        let address = MemberAddress {
            user_id: Some(user.user_id.clone()),
            user_email: user.user_email.clone(),
        };
        let mut changes: Vec<(String, Vec<Member>)> = Vec::new();
        for team in teams {
            let cleanup =
                cleanup_members_with_roles(&team.fields.base.members_with_roles, &address);
            if !cleanup.removed.is_empty() {
                changes.push((team.fields.base.team_id, cleanup.kept));
            }
        }
        for (team_id, kept) in changes {
            self.session.write_roster(&team_id, &kept).await?;
        }
        Ok(())
    }

    // keys, their JWT mapping cache keys, the key audits, then both cache invalidations
    async fn delete_keys(
        &self,
        user_ids: &[String],
        caller: &RemovalCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), UserDeleteError> {
        let keys = self.session.keys_for_users(user_ids).await?;
        let hashed_tokens: Vec<String> = keys
            .iter()
            .filter_map(|key| key.token.as_ref())
            .map(|token| token.expose_secret().to_owned())
            .collect();
        let jwt_cache_keys =
            // ast-grep-ignore: no-long-names
            get_jwt_key_mapping_cache_keys_for_tokens(&hashed_tokens, self.jwt).await?;
        self.session.delete_keys(user_ids).await?;
        if !keys.is_empty() {
            let key_caller = caller.key_event_caller();
            create_key_deleted_audit_logs(
                self.key_audit,
                keys.into_iter().map(Ok::<_, serde_json::Error>),
                &key_caller,
                litellm_changed_by,
            )
            .map_err(UserKeyAuditError::from)?;
        }
        self.invalidation.delete_key_objects(&hashed_tokens).await?;
        self.invalidation
            .evict_and_broadcast(&jwt_cache_keys)
            .await?;
        Ok(())
    }
}

fn group_org_ids(grants: Vec<OrganizationGrant>) -> BTreeMap<String, BTreeSet<String>> {
    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for grant in grants {
        if grant.organization_id.is_empty() {
            continue;
        }
        grouped
            .entry(grant.user_id)
            .or_default()
            .insert(grant.organization_id);
    }
    grouped
}
