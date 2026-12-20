pub(super) const EMAIL_SQL: &str =
    "SELECT row_to_json(u)::text FROM \"LiteLLM_UserTable\" u WHERE u.\"user_email\" = $1";
pub(super) const APPEND_SQL: &str = "UPDATE \"LiteLLM_UserTable\" AS u SET \"teams\" = array_append(u.\"teams\", $2) WHERE u.\"user_id\" = $1 AND NOT ($2 = ANY(u.\"teams\"))";
// the membership's included budget relation, and a conflict update that leaves every stored value as it was
pub(super) const MEMBERSHIP_SQL: &str = "WITH target AS (INSERT INTO \"LiteLLM_TeamMembership\" AS t (\"user_id\", \"team_id\", \"budget_id\") VALUES ($1, $2, $3) ON CONFLICT (\"user_id\", \"team_id\") DO UPDATE SET \"user_id\" = EXCLUDED.\"user_id\" RETURNING t.*) SELECT (to_jsonb(target) || jsonb_build_object('litellm_budget_table', (SELECT to_jsonb(budget.*) FROM \"LiteLLM_BudgetTable\" AS budget WHERE budget.\"budget_id\" = target.\"budget_id\")))::text FROM target";
