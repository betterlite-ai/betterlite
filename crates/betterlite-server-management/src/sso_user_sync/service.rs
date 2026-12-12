use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_role_claims::error::RoleClaimError;
use betterlite_auth::jwt_role_claims::role_map::litellm_role;
use betterlite_config::sections::jwt_settings;
use betterlite_config::sections::jwt_settings::records::UserRole as ConfigRole;
use betterlite_config::sections::user_fields::PROXY_ADMIN_ROLE;
use betterlite_config::sso_user_sync::Settings;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::KeyUserWriteError;

use crate::user_fields::membership::TeamMemberAdder;
use crate::user_management::{CreateEffects, CreateRun};

use super::identity::{SsoUserIdentity, build_sso_user_update_data, role_update};
use super::insert::insert_sso_user;
use super::membership::add_user_to_sso_teams;
use super::values::SsoUserDefinedValues;
use super::writes::SsoUserWrites;

pub struct SsoUserInfo {
    pub user: Option<LiteLLMUserTable>,
    pub values: Option<SsoUserDefinedValues>,
}

#[derive(Debug, thiserror::Error)]
pub enum SsoJwtError {
    #[error(transparent)]
    Role(#[from] RoleClaimError),
    #[error(transparent)]
    Write(#[from] KeyUserWriteError),
    #[error(transparent)]
    Cache(#[from] UserCacheError),
}

// get_user_object with user_id_upsert=False, and its failure logged at debug before the lookup returns nothing.
#[async_trait]
pub trait SsoUserLookup: Send + Sync {
    async fn find_user(
        &self,
        user_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable>;
}

#[async_trait]
impl SsoUserLookup for UserLookup {
    async fn find_user(
        &self,
        user_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable> {
        let request = UserLookupRequest {
            user_id,
            sso_user_id: user_id,
            user_email: email,
            user_id_upsert: false,
            check_db_only: None,
        };
        match self.get_user_object(request).await {
            Ok(found) => found,
            Err(error) => {
                tracing::debug!("Error getting user object: {error}");
                None
            }
        }
    }
}

pub struct SsoSync<'deps> {
    pub settings: &'deps Settings,
    pub jwt: Option<&'deps jwt_settings::Settings>,
    pub lookup: &'deps dyn SsoUserLookup,
    pub writes: &'deps dyn SsoUserWrites,
    pub cache: &'deps dyn UserCache,
    pub team_adder: &'deps dyn TeamMemberAdder,
}

impl SsoSync<'_> {
    // get_user_info_from_db: the alternate id first, then the identity's id, both with the identity's email.
    pub async fn get_user_info<Effects>(
        &self,
        run: &CreateRun<'_, Effects>,
        identity: SsoUserIdentity<'_>,
        alternate_user_id: Option<&str>,
        values: Option<SsoUserDefinedValues>,
    ) -> SsoUserInfo
    where
        Effects: CreateEffects,
    {
        let email = identity
            .openid()
            .and_then(|openid| openid.email.as_deref())
            .map(str::to_lowercase);
        let identity_id = identity.openid().and_then(|openid| openid.id.as_deref());
        let user = self
            .lookup_candidates(alternate_user_id, identity_id, email.as_deref())
            .await;
        tracing::debug!(
            ?user,
            defaults = ?self.settings.default_internal_user_params,
            "user_info"
        );
        let info = self
            .upsert_user(
                run,
                identity,
                email.as_deref(),
                SsoUserInfo { user, values },
            )
            .await;
        add_user_to_sso_teams(self.team_adder, identity, info.user.as_ref()).await;
        info
    }

    async fn lookup_candidates(
        &self,
        alternate_user_id: Option<&str>,
        identity_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable> {
        let mut candidates: Vec<&str> = Vec::new();
        if let Some(alternate) = alternate_user_id {
            candidates.push(alternate);
        }
        if let Some(identity) = identity_id {
            candidates.push(identity);
        }
        let mut user = None;
        for candidate in candidates {
            user = self.lookup.find_user(Some(candidate), email).await;
            if user.is_some() {
                break;
            }
        }
        user
    }

    // upsert_sso_user: an existing row is updated and returned unchanged, and a missing row goes through insert_sso_user.
    pub async fn upsert_user<Effects>(
        &self,
        run: &CreateRun<'_, Effects>,
        identity: SsoUserIdentity<'_>,
        user_email: Option<&str>,
        info: SsoUserInfo,
    ) -> SsoUserInfo
    where
        Effects: CreateEffects,
    {
        let SsoUserInfo { user, values } = info;
        let Some(stored) = user else {
            return self.insert_user(run, identity, values).await;
        };
        let data = build_sso_user_update_data(identity, user_email, stored.user_alias.as_deref());
        if let Err(error) = self.writes.write_update(&stored.user_id, &data).await {
            tracing::error!("Error upserting SSO user into LiteLLM DB: {error}");
        }
        SsoUserInfo {
            user: Some(stored),
            values,
        }
    }

    async fn insert_user<Effects>(
        &self,
        run: &CreateRun<'_, Effects>,
        identity: SsoUserIdentity<'_>,
        values: Option<SsoUserDefinedValues>,
    ) -> SsoUserInfo
    where
        Effects: CreateEffects,
    {
        tracing::info!("user not in DB, inserting user into LiteLLM DB");
        match insert_sso_user(run, identity, values.as_ref(), self.settings).await {
            Ok(outcome) => SsoUserInfo {
                user: outcome.user,
                values: outcome.values,
            },
            Err(failure) => {
                tracing::error!(
                    "Error upserting SSO user into LiteLLM DB: {}",
                    failure.error
                );
                SsoUserInfo {
                    user: None,
                    values: failure.values,
                }
            }
        }
    }

    // _sync_user_role_from_jwt_role_map: values first, then only a changed DB role, then B733's user cache.
    pub async fn sync_role_from_jwt_map(
        &self,
        claims: Option<&TypedValue>,
        user: Option<&mut LiteLLMUserTable>,
        values: Option<&mut SsoUserDefinedValues>,
    ) -> Result<(), SsoJwtError> {
        let (Some(jwt), Some(jwt_claims)) = (self.jwt, claims) else {
            return Ok(());
        };
        if !jwt.sync.sync_user_role_and_teams {
            return Ok(());
        }
        if jwt
            .sync
            .jwt_litellm_role_map
            .as_ref()
            .is_none_or(Vec::is_empty)
        {
            return Ok(());
        }
        let Some(mapped) = litellm_role(jwt_claims, jwt)? else {
            return Ok(());
        };
        let role = role_text(mapped);
        tracing::info!("SSO jwt_litellm_role_map matched role: {role}");
        if let Some(carried) = values {
            carried.user_role = Some(role.to_owned());
        }
        let Some(stored) = user else {
            return Ok(());
        };
        if stored.user_role.as_deref() == Some(role) {
            return Ok(());
        }
        self.writes
            .write_update(&stored.user_id, &role_update(role))
            .await?;
        stored.user_role = Some(role.to_owned());
        self.cache
            .write(&stored.user_id, stored, self.cache.management_ttl())
            .await?;
        Ok(())
    }

    // check_and_update_if_proxy_admin_id: only the configured PROXY_ADMIN_ID promotes, and an existing proxy admin is left alone.
    pub async fn promote_proxy_admin(
        &self,
        user_id: &str,
        user_role: String,
    ) -> Result<String, KeyUserWriteError> {
        if self.settings.proxy_admin_id.as_deref() != Some(user_id) {
            return Ok(user_role);
        }
        if user_role == PROXY_ADMIN_ROLE {
            return Ok(user_role);
        }
        self.writes
            .write_update(user_id, &role_update(PROXY_ADMIN_ROLE))
            .await?;
        Ok(PROXY_ADMIN_ROLE.to_owned())
    }
}

const fn role_text(role: ConfigRole) -> &'static str {
    match role {
        ConfigRole::ProxyAdmin => "proxy_admin",
        ConfigRole::ProxyAdminViewer => "proxy_admin_viewer",
        ConfigRole::OrgAdmin => "org_admin",
        ConfigRole::InternalUser => "internal_user",
        ConfigRole::InternalUserViewer => "internal_user_viewer",
        ConfigRole::Team => "team",
        ConfigRole::Customer => "customer",
    }
}
