use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::credentials::{CredentialItem, CredentialValues};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_db::resource_rows::ResourceRowsError;
use betterlite_db::resource_rows::credential::CredentialItem as StoredCredential;
use betterlite_server_management::db_row_decrypt::credentials::decrypt_credential;

use super::DeploymentSync;
use super::error::DeploymentSyncError;
use crate::config_boot::config_values::credential_list;

// get_credentials' body: a failure goes back to the caller, which logs it, and the credential list keeps its entries
pub(super) async fn reconcile_credentials(
    sync: &DeploymentSync,
    db: Option<PrismaClient<'_>>,
) -> Result<(), DeploymentSyncError> {
    let rows = sync.ports.credentials.read_credentials(db).await?;
    let mut credentials = Vec::with_capacity(rows.len());
    for row in rows {
        let stored = stored_credential(row)?;
        let base = stored.fields.base;
        let item = CredentialItem {
            credential_name: base.credential_name,
            credential_info: base.credential_info,
            credential_values: CredentialValues::from(stored.fields.credential_values),
        };
        credentials.push(decrypt_credential(&item, &sync.data.cipher));
    }
    let config = sync.ports.config.reload_config().await?;
    let configured = credential_list(&config.values)?;
    let combined: BTreeSet<&str> = credentials
        .iter()
        .chain(configured.iter())
        .map(|credential| credential.credential_name.as_str())
        .collect();
    drop_unnamed_credentials(sync, &combined);
    sync.ports.registry.upsert_credentials(credentials);
    Ok(())
}

// delete_credentials: anything in memory that neither the database nor config credential_list names goes
fn drop_unnamed_credentials(sync: &DeploymentSync, combined: &BTreeSet<&str>) {
    for credential in sync.ports.registry.credential_list() {
        if !combined.contains(credential.credential_name.as_str()) {
            sync.ports
                .registry
                .remove_credential(&credential.credential_name);
        }
    }
}

// CredentialItem(**credential): the row's own fields, with a missing values or info mapping read as empty
fn stored_credential(row: JsonData) -> Result<StoredCredential, DeploymentSyncError> {
    let JsonData::Object(mut fields) = row else {
        return Err(DeploymentSyncError::from(ResourceRowsError::NotAnObject));
    };
    let Some(name) = fields.remove("credential_name") else {
        return Err(DeploymentSyncError::from(CredentialError::MissingName));
    };
    let empty = || JsonData::Object(BTreeMap::new());
    let mut model = BTreeMap::new();
    model.insert("credential_name".to_owned(), name);
    model.insert(
        "credential_values".to_owned(),
        fields.remove("credential_values").unwrap_or_else(empty),
    );
    model.insert(
        "credential_info".to_owned(),
        fields.remove("credential_info").unwrap_or_else(empty),
    );
    Ok(StoredCredential::try_from(JsonData::Object(model))?)
}
