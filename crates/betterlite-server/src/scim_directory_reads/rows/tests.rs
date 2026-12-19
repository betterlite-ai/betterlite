#![cfg(test)]

use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::user_repository::projection::UserRecordError;

use super::{team_record_failure, user_record_failure};

#[test]
fn scim_directory_reads_user_row_errors_keep_the_user_decoder_context() {
    let error = user_record_failure(UserRecordError::NotAnObject);
    assert_eq!(error.to_string(), "the user lookup failed");
}

#[test]
fn scim_directory_reads_team_row_errors_keep_the_team_decoder_context() {
    let error = team_record_failure(TeamRecordError::NotAnObject);
    assert_eq!(error.to_string(), "the team lookup failed");
}
