use std::slice::from_ref;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use uuid::Uuid;

use crate::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest,
};
use crate::organization_members::error::MemberError;
use crate::organization_members::service::{
    AddContext, AddedMembers, MemberDefaults, verify_access,
};
use crate::organization_members::store::OrganizationMemberStore;

// organization_member_add: the db check, the access guard, the existence check, then one member at a time
pub async fn add_members(
    context: &AddContext<'_>,
    request: &OrganizationMemberAddRequest,
) -> Result<AddedMembers, MemberError> {
    let Some(store) = context.store else {
        return Err(MemberError::DatabaseNotConnected);
    };
    verify_access(context.access, &request.organization_id, context.caller).await?;
    if !store.organization_exists(&request.organization_id).await? {
        return Err(MemberError::OrganizationNotFound(
            request.organization_id.clone(),
        ));
    }
    let members: &[OrgMember] = match &request.member {
        OneOrMany::One(member) => from_ref(member),
        OneOrMany::Many(members) => members,
    };
    let mut users = Vec::with_capacity(members.len());
    let mut memberships = Vec::with_capacity(members.len());
    for member in members {
        let user = resolve_user(store, member, context.defaults).await?;
        let role = member.role.to_string();
        let membership = store
            .create_membership(&request.organization_id, &user.user_id, &role)
            .await?;
        users.push(user);
        memberships.push(membership);
    }
    Ok(AddedMembers {
        organization_id: request.organization_id.clone(),
        users,
        memberships,
    })
}

// add_member_to_organization: user_id wins, the email is tried only when the id row is absent
async fn resolve_user(
    store: &dyn OrganizationMemberStore,
    member: &OrgMember,
    defaults: &MemberDefaults,
) -> Result<LiteLLMUserTable, MemberError> {
    let id_row = match member.base.user_id.as_deref() {
        Some(user_id) => store.find_user_by_id(user_id).await?,
        None => None,
    };
    let email_rows = match (&member.base.user_email, &id_row) {
        (Some(email), None) => match store.find_users_by_email(email).await {
            Ok(rows) => rows,
            Err(error) => {
                return Err(MemberError::EmailLookup {
                    email: email.clone(),
                    source: error.to_string(),
                });
            }
        },
        _ => Vec::new(),
    };
    if id_row.is_none() && email_rows.is_empty() {
        return create_user(store, member, defaults).await;
    }
    if email_rows.len() > 1 {
        return Err(MemberError::MultipleEmailUsers);
    }
    if let Some(row) = email_rows.into_iter().next() {
        return Ok(row);
    }
    id_row.ok_or_else(|| MemberError::UserMissing {
        user_id: member.base.user_id.clone(),
        user_email: member.base.user_email.clone(),
    })
}

async fn create_user(
    store: &dyn OrganizationMemberStore,
    member: &OrgMember,
    defaults: &MemberDefaults,
) -> Result<LiteLLMUserTable, MemberError> {
    let user_id = match member.base.user_id.as_deref() {
        Some(user_id) => user_id.to_owned(),
        None => Uuid::new_v4().to_string(),
    };
    let fields = defaults
        .settings
        .internal_user_defaults(
            defaults.params.as_ref(),
            &user_id,
            member.base.user_email.as_deref(),
        )?
        .fields()?;
    store
        .insert_user(&fields)
        .await?
        .ok_or_else(|| MemberError::UserObjectMissing {
            user_id: member.base.user_id.clone(),
            user_email: member.base.user_email.clone(),
        })
}
