use super::preflight::Precheck;
use super::tables::UserBatchDeletion;
use crate::user_contracts::bulk_delete::UserDeleteResult;

// what the transaction left behind: the committed rewrites, or the message it rolled back with
pub enum BatchOutcome {
    Deleted(UserBatchDeletion),
    RolledBack(String),
}

#[must_use]
pub fn build_results(
    request_ids: &[String],
    precheck: &Precheck,
    outcome: &BatchOutcome,
) -> Vec<UserDeleteResult> {
    let mut results = Vec::with_capacity(request_ids.len());
    for (index, user_id) in request_ids.iter().enumerate() {
        results.push(result_for(index, user_id, request_ids, precheck, outcome));
    }
    results
}

// a duplicate is reported first, then the precheck error, then the rollback, then success
fn result_for(
    index: usize,
    user_id: &str,
    request_ids: &[String],
    precheck: &Precheck,
    outcome: &BatchOutcome,
) -> UserDeleteResult {
    let is_duplicate = request_ids.get(..index).is_some_and(|earlier| {
        earlier
            .iter()
            .any(|earlier_id| earlier_id.as_str() == user_id)
    });
    if is_duplicate {
        return UserDeleteResult {
            user_id: user_id.to_owned(),
            user_email: None,
            success: false,
            teams_removed: Vec::new(),
            error: Some(format!("Duplicate user_id in request: {user_id}")),
        };
    }
    if let Some(error) = precheck.errors.get(user_id).and_then(Option::as_ref) {
        return UserDeleteResult {
            user_id: user_id.to_owned(),
            user_email: None,
            success: false,
            teams_removed: Vec::new(),
            error: Some(error.clone()),
        };
    }
    let user_email = precheck
        .rows_by_id
        .get(user_id)
        .and_then(|row| row.user_email.clone());
    match outcome {
        BatchOutcome::RolledBack(message) => UserDeleteResult {
            user_id: user_id.to_owned(),
            user_email,
            success: false,
            teams_removed: Vec::new(),
            error: Some(format!("Failed to delete user: {message}")),
        },
        BatchOutcome::Deleted(deletion) => UserDeleteResult {
            user_id: user_id.to_owned(),
            user_email,
            success: true,
            teams_removed: deletion
                .removals
                .iter()
                .filter(|(_, removal)| removal.removed.contains(user_id))
                .map(|(team_id, _)| team_id.clone())
                .collect(),
            error: None,
        },
    }
}
