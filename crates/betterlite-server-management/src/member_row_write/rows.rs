use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::user_repository::projection::decode_user_record;

use crate::member_row_write::error::MemberRowWriteError;

pub(super) const EMAIL_SQL: &str =
    "SELECT row_to_json(u)::text FROM \"LiteLLM_UserTable\" u WHERE u.\"user_email\" = $1";
pub(super) const APPEND_SQL: &str = "UPDATE \"LiteLLM_UserTable\" AS u SET \"teams\" = array_append(u.\"teams\", $2) WHERE u.\"user_id\" = $1 AND NOT ($2 = ANY(u.\"teams\"))";
// the membership's included budget relation, and a conflict update that leaves every stored value as it was
pub(super) const MEMBERSHIP_SQL: &str = "WITH target AS (INSERT INTO \"LiteLLM_TeamMembership\" AS t (\"user_id\", \"team_id\", \"budget_id\") VALUES ($1, $2, $3) ON CONFLICT (\"user_id\", \"team_id\") DO UPDATE SET \"user_id\" = EXCLUDED.\"user_id\" RETURNING t.*) SELECT (to_jsonb(target) || jsonb_build_object('litellm_budget_table', (SELECT to_jsonb(budget.*) FROM \"LiteLLM_BudgetTable\" AS budget WHERE budget.\"budget_id\" = target.\"budget_id\")))::text FROM target";

pub(super) fn user_row(text: &str) -> Result<LiteLLMUserTable, MemberRowWriteError> {
    decode_user_record(text.as_bytes())?.ok_or(MemberRowWriteError::MissingRow { field: "user" })
}

pub(super) fn membership_row(text: &str) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
    serde_json::from_str(text).map_err(MemberRowWriteError::Membership)
}
