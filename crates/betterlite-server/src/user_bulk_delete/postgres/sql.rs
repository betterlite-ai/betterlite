// the caller's administered organizations, filtered on the role label the caller's membership rows carry
pub const ORG_ADMIN_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_OrganizationMembership" AS entry WHERE entry."user_id" = $1 AND entry."user_role" = $2"#;
// the target users' memberships, read only for a non-admin caller
pub const TARGET_ORGS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_OrganizationMembership" AS entry WHERE entry."user_id" = ANY($1::TEXT[])"#;
pub const USERS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_UserTable" AS entry WHERE entry."user_id" = ANY($1::TEXT[])"#;
pub const TEAM_MEMBERSHIPS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_TeamMembership" AS entry WHERE entry."user_id" = ANY($1::TEXT[])"#;
pub const EXISTING_TEAMS_SQL: &str =
    r#"SELECT "team_id" FROM "LiteLLM_TeamTable" WHERE "team_id" = ANY($1::TEXT[])"#;
pub const USER_KEYS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."user_id" = ANY($1::TEXT[])"#;
pub const DELETE_USER_KEYS_SQL: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "user_id" = ANY($1::TEXT[])"#;
pub const DELETE_INVITATIONS_SQL: &str = r#"DELETE FROM "LiteLLM_InvitationLink" WHERE "user_id" = ANY($1::TEXT[]) OR "created_by" = ANY($1::TEXT[]) OR "updated_by" = ANY($1::TEXT[])"#;
pub const DELETE_ORG_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_OrganizationMembership" WHERE "user_id" = ANY($1::TEXT[])"#;
pub const DELETE_TEAM_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "user_id" = ANY($1::TEXT[])"#;
pub const DELETE_USERS_SQL: &str =
    r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = ANY($1::TEXT[])"#;

// one team's rewrite, the same statements B1202's team removal runs
pub const REQUESTED_USERS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_UserTable" AS entry WHERE entry."user_id" = ANY($1::TEXT[]) OR entry."user_email" = ANY($2::TEXT[])"#;
pub const TEAM_KEYS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."team_id" = $1 AND entry."user_id" = ANY($2::TEXT[])"#;
pub const WRITE_ROSTER_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = to_jsonb($2::TEXT), "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "team_id" = $1"#;
pub const WRITE_TEAMS_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "teams" = $2::TEXT[], "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "user_id" = $1"#;
pub const DELETE_TEAM_MEMBERS_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 AND "user_id" = ANY($2::TEXT[])"#;
pub const DELETE_TEAM_KEYS_SQL: &str = r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "team_id" = $1 AND "user_id" = ANY($2::TEXT[])"#;
