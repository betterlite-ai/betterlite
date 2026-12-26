mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::scim_role_settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use http::StatusCode;
use serde::Serialize;
use thiserror::Error;

use crate::key_create_caller::CreateCaller;
use crate::proxy_request_contracts::ContractError;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::scim_access_reconciliation::membership::proxy_admin;
use crate::scim_member_identity::classified::{
    PartitionedMembers, SkipReason, admitted_member_ids, partition_classified_members,
};
use crate::scim_member_identity::error::ScimMemberIdentityError;
use crate::scim_member_identity::resolver::MemberResolver;
use crate::scim_records::group::{Group, Member};
use crate::user_fields::duplicates::{
    DuplicateField, DuplicateLookupError, DuplicateQuery, DuplicateUserLookup as _,
    PostgresDuplicateLookup,
};
use crate::user_fields::membership::{OrganizationMemberAdder, TeamMemberAdder};
use crate::user_fields::projections::PostgresUserTeams;
use crate::user_management::error::CreateError;
use crate::user_management::fields::Fields;
use crate::user_management::{CreateEffects, CreateRun, CreateSettings, new_user};

pub const GROUP_PATCH: &str = "scim_group_patch";

#[derive(Debug, Default, Serialize)]
pub struct GroupMemberExtractionResult {
    pub existing_member_ids: Vec<String>,
    pub created_users: Vec<Fields>,
    pub all_member_ids: Vec<String>,
}

#[derive(Debug, Error)]
pub enum ProvisionError {
    #[error(transparent)]
    Identity(#[from] ScimMemberIdentityError),
    #[error(
        "Member ID '{value}' matches multiple users. Resolve the duplicate, removing any shadowing SCIM placeholder, before assigning group membership."
    )]
    Ambiguous { value: String },
    #[error(
        "User '{value}' does not exist. Create the user via POST /Users before adding to a group."
    )]
    Unknown { value: String },
    #[error("Failed to create user '{user_id}' while provisioning group membership.")]
    Missing { user_id: String },
    #[error("Failed to check the user after a group provisioning failure.")]
    Lookup(#[from] DuplicateLookupError),
}

impl ProvisionError {
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::Identity(error) => error.status_code(),
            Self::Ambiguous { .. } | Self::Unknown { .. } => StatusCode::BAD_REQUEST,
            Self::Missing { .. } | Self::Lookup(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug, Error)]
enum PlaceholderError<Effect> {
    #[error("invalid user request: {0}")]
    Request(#[from] ContractError),
    #[error("cannot build proxy admin")]
    Admin(#[from] AuthError),
    #[error("cannot encode the request or caller")]
    Encoding(#[from] serde_json::Error),
    #[error("new_user failed: {0}")]
    Create(#[source] CreateError<Effect>),
}

#[derive(Serialize)]
struct Placeholder<'member> {
    user_id: &'member str,
    user_email: &'member str,
    user_alias: Option<&'member str>,
    metadata: BTreeMap<&'static str, &'member str>,
    auto_create_key: bool,
    user_role: Option<&'member JsonData>,
}

pub struct Provisioner<'deps, Effects> {
    pub stores: &'deps RoutedStores,
    pub scim: &'deps scim_role_settings::Settings,
    pub settings: CreateSettings<'deps>,
    pub effects: &'deps Effects,
    pub team_adder: &'deps dyn TeamMemberAdder,
    pub org_adder: &'deps dyn OrganizationMemberAdder,
}

impl<Effects> Provisioner<'_, Effects>
where
    Effects: CreateEffects,
{
    pub async fn extract_group_member_ids(
        &self,
        group: &Group,
    ) -> Result<GroupMemberExtractionResult, ProvisionError> {
        if self.stores.writer.pool.is_none() {
            return Err(ProvisionError::Identity(
                ScimMemberIdentityError::NoDatabase,
            ));
        }
        let members = group.members.as_deref().unwrap_or_default();
        self.resolve_group_member_ids(members, "scim_group_membership")
            .await
    }

    pub async fn resolve_group_member_ids(
        &self,
        members: &[Member],
        created_via: &str,
    ) -> Result<GroupMemberExtractionResult, ProvisionError> {
        let resolver = MemberResolver {
            stores: self.stores,
        };
        let mut classified = Vec::with_capacity(members.len());
        for member in members {
            classified.push(resolver.classify_group_member(member).await?);
        }
        let mut partition = partition_classified_members(&classified);
        self.preflight(&partition)?;
        let mut admitted = BTreeSet::new();
        partition
            .unknown_ids
            .retain(|id| admitted.insert(id.clone()));
        for user_id in &partition.unknown_ids {
            tracing::warn!(%user_id, "SCIM: creating placeholder for unmatched member. An existing SSO account may remain outside the team");
        }
        let mut created_users = Vec::new();
        for user_id in partition.unknown_ids {
            if let Some(created) = self.ensure_group_member_user(&user_id, created_via).await? {
                created_users.push(created);
            }
        }
        Ok(GroupMemberExtractionResult {
            existing_member_ids: partition.resolved_ids,
            created_users,
            all_member_ids: admitted_member_ids(&classified, &admitted),
        })
    }

    fn preflight(&self, partition: &PartitionedMembers) -> Result<(), ProvisionError> {
        for skipped in &partition.skipped {
            let reason = match skipped.reason {
                SkipReason::NestedGroup => "nested_group",
                SkipReason::NonUserType => "non_user_type",
                SkipReason::ExistingTeam => "existing_team",
            };
            tracing::info!(value = %skipped.value, %reason, "SCIM: ignoring non-user group member");
        }
        if let Some(value) = partition.ambiguous_values.first() {
            return Err(ProvisionError::Ambiguous {
                value: value.clone(),
            });
        }
        if let Some(value) = partition
            .unknown_ids
            .first()
            .filter(|_| !self.scim.scim_upsert_user)
        {
            return Err(ProvisionError::Unknown {
                value: value.clone(),
            });
        }
        Ok(())
    }

    pub async fn ensure_group_member_user(
        &self,
        user_id: &str,
        created_via: &str,
    ) -> Result<Option<Fields>, ProvisionError> {
        if let Some(created) = self
            .create_user_if_not_exists(user_id, Some(created_via))
            .await
        {
            return Ok(Some(created));
        }
        // Only a committed row keyed by the raw id can stand in for our failed insert.
        let lookup = PostgresDuplicateLookup {
            store: &self.stores.writer,
        };
        let query = DuplicateQuery {
            field: DuplicateField::Id,
            value: user_id,
        };
        if lookup.existing_value(&query).await?.is_some() {
            return Ok(None);
        }
        Err(ProvisionError::Missing {
            user_id: user_id.to_owned(),
        })
    }

    pub async fn create_user_if_not_exists(
        &self,
        user_id: &str,
        via: Option<&str>,
    ) -> Option<Fields> {
        let created_via = via.unwrap_or("scim_group");
        match self.create_placeholder(user_id, created_via).await {
            Ok(created) => {
                tracing::info!(%user_id, %created_via, "SCIM: created user");
                Some(created)
            }
            Err(error) => {
                tracing::error!(%user_id, %error, "SCIM: failed to create user");
                None
            }
        }
    }

    async fn create_placeholder(
        &self,
        user_id: &str,
        created_via: &str,
    ) -> Result<Fields, PlaceholderError<Effects::Error>> {
        let viewer = JsonData::String(UserRole::InternalUserViewer.to_string());
        let user_role = self
            .settings
            .defaults
            .map_or(Some(&viewer), |params| params.values.get("user_role"));
        let placeholder = Placeholder {
            user_id,
            user_email: user_id,
            user_alias: None,
            metadata: BTreeMap::from([("created_via", created_via)]),
            auto_create_key: false,
            user_role,
        };
        let request = NewUserRequest::from_value(&serde_json::to_value(placeholder)?)?;
        let auth = proxy_admin()?;
        let caller = CreateCaller::from_auth(&auth)?;
        let store = self.stores.writer.as_ref();
        let run = CreateRun {
            effects: self.effects,
            duplicates: Some(&PostgresDuplicateLookup { store }),
            team_rows: &PostgresUserTeams { store },
            team_adder: self.team_adder,
            org_adder: self.org_adder,
            auth: &auth,
            caller: &caller,
            settings: CreateSettings {
                fields: self.settings.fields,
                defaults: self.settings.defaults,
                teams: self.settings.teams,
                reset: self.settings.reset,
                clocks: self.settings.clocks,
                zones: self.settings.zones,
            },
        };
        Box::pin(new_user(&run, &request))
            .await
            .map_err(PlaceholderError::Create)
    }
}
