use std::collections::BTreeSet;

use super::bounded::bounded;
use super::contracts::{BULK_NEW_USER_CONCURRENCY, PreparedUser, RowFailure, UserCreateData};
use super::error::BulkWriteError;
use super::error_message::{Failure, error_message};
use super::payload::user_create_payload;
use super::ports::{MetadataFold, UserTableActions};
use crate::key_policy_fields::KeyClock;

// _insert_users: one create_many, then a readback decides whether the batch landed or each row retries alone
pub async fn insert_users(
    users: &dyn UserTableActions,
    prepared: &[PreparedUser],
    clock: KeyClock<'_>,
    metadata: &dyn MetadataFold,
) -> Result<(Vec<PreparedUser>, Vec<RowFailure>), BulkWriteError> {
    if prepared.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let payloads = create_payloads(prepared, clock, metadata)?;
    let failure = match users.create_many(&payloads).await {
        Ok(()) => return Ok((prepared.to_vec(), Vec::new())),
        Err(failure) => failure,
    };
    tracing::warn!(
        error = %failure,
        "/user/bulk_new: create_many failed, retrying rows individually"
    );
    let outcome_unknown = failure.is_infrastructure();
    let requested: Vec<String> = payloads.iter().map(|row| row.user_id.clone()).collect();
    let landed = users.find_user_ids(&requested).await?;
    // create_many is one INSERT: after a lost response the full set is ours, a partial set belongs to another request
    if outcome_unknown && landed == requested.iter().cloned().collect::<BTreeSet<String>>() {
        return Ok((prepared.to_vec(), Vec::new()));
    }
    let (taken, retried, retry_payloads) = split_rows(prepared, &payloads, &landed);
    let outcomes = bounded(
        BULK_NEW_USER_CONCURRENCY,
        retry_payloads
            .into_iter()
            .map(|payload| users.create(payload))
            .collect(),
    )
    .await;
    Ok(collect_inserted(prepared, &taken, &retried, &outcomes))
}

fn create_payloads(
    prepared: &[PreparedUser],
    clock: KeyClock<'_>,
    metadata: &dyn MetadataFold,
) -> Result<Vec<UserCreateData>, BulkWriteError> {
    let mut payloads = Vec::with_capacity(prepared.len());
    for user in prepared {
        payloads.push(user_create_payload(user, clock, metadata)?);
    }
    Ok(payloads)
}

type Split<'rows> = (
    Vec<&'rows PreparedUser>,
    Vec<&'rows PreparedUser>,
    Vec<&'rows UserCreateData>,
);

fn split_rows<'rows>(
    prepared: &'rows [PreparedUser],
    payloads: &'rows [UserCreateData],
    landed: &BTreeSet<String>,
) -> Split<'rows> {
    let mut taken = Vec::new();
    let mut retried = Vec::new();
    let mut retry_payloads = Vec::new();
    for (user, payload) in prepared.iter().zip(payloads.iter()) {
        if landed.contains(&user.row.user_id) {
            taken.push(user);
        } else {
            retried.push(user);
            retry_payloads.push(payload);
        }
    }
    (taken, retried, retry_payloads)
}

fn collect_inserted(
    prepared: &[PreparedUser],
    taken: &[&PreparedUser],
    retried: &[&PreparedUser],
    outcomes: &[Result<(), BulkWriteError>],
) -> (Vec<PreparedUser>, Vec<RowFailure>) {
    let mut failures = Vec::with_capacity(taken.len().saturating_add(retried.len()));
    let mut failed_ids = BTreeSet::new();
    for user in taken {
        failed_ids.insert(user.row.user_id.clone());
        failures.push(conflict(user));
    }
    for (user, outcome) in retried.iter().zip(outcomes.iter()) {
        if let Err(error) = outcome {
            let message = error_message(&Failure::Other(&error.to_string()));
            failed_ids.insert(user.row.user_id.clone());
            failures.push(RowFailure {
                index: user.pending.index,
                user_id: Some(user.pending.user_id.clone()),
                user_email: user.row.user_email.clone(),
                error: message,
            });
        }
    }
    let created = prepared
        .iter()
        .filter(|user| !failed_ids.contains(&user.row.user_id))
        .cloned()
        .collect();
    (created, failures)
}

fn conflict(user: &PreparedUser) -> RowFailure {
    RowFailure {
        index: user.pending.index,
        user_id: Some(user.pending.user_id.clone()),
        user_email: user.row.user_email.clone(),
        error: format!("User id={} already exists", user.row.user_id),
    }
}
