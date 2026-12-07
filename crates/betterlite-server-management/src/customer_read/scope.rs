use std::collections::BTreeMap;
use std::future::Future;
use std::str::FromStr as _;

use betterlite_auth::user_roles::UserRole;
use serde::Deserialize;

use super::error::{CustomerActivityError, StoreError};

pub const CUSTOMER_ID_FIELD: &str = "end_user_id";

// the two columns resolve_customer_daily_activity_scope maps into entity_metadata_field
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EndUserAliasRow {
    pub user_id: String,
    #[serde(default)]
    pub alias: Option<String>,
}

// the scope the activity endpoint hands get_daily_activity
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomerDailyActivityScope {
    pub end_user_ids: Option<Vec<String>>,
    pub end_user_metadata: BTreeMap<String, Option<String>>,
}

// B700's find_many_in when ids are explicit, otherwise find_many(where={}); the adapter owns the table
pub trait CustomerAliasStore: Send + Sync {
    fn end_user_aliases(
        &self,
        end_user_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<EndUserAliasRow>, StoreError>> + Send;
}

pub async fn resolve_customer_daily_activity_scope<S>(
    store: &S,
    end_user_ids: Option<&[String]>,
) -> Result<CustomerDailyActivityScope, StoreError>
where
    S: CustomerAliasStore + ?Sized + Sync,
{
    let aliases = store.end_user_aliases(end_user_ids).await?;
    let mut end_user_metadata = BTreeMap::new();
    for alias in aliases {
        end_user_metadata.insert(alias.user_id, alias.alias);
    }
    Ok(CustomerDailyActivityScope {
        end_user_ids: end_user_ids.map(<[String]>::to_vec),
        end_user_metadata,
    })
}

// LiteLLM compares the caller's role with PROXY_ADMIN and PROXY_ADMIN_VIEW_ONLY only.
#[must_use]
pub fn customer_daily_activity_is_admin(role: Option<&str>) -> bool {
    let Some(role) = role else {
        return false;
    };
    matches!(
        UserRole::from_str(role),
        Ok(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    )
}

pub fn require_customer_activity_admin(role: Option<&str>) -> Result<(), CustomerActivityError> {
    if customer_daily_activity_is_admin(role) {
        return Ok(());
    }
    Err(CustomerActivityError::AdminOnly {
        role: role.unwrap_or("None").to_owned(),
    })
}

// a truthy parameter splits on commas without trimming or deduplication; an empty one is absent
pub fn comma_ids(value: Option<&str>) -> Option<Vec<String>> {
    value
        .filter(|text| !text.is_empty())
        .map(|text| text.split(',').map(str::to_owned).collect())
}
