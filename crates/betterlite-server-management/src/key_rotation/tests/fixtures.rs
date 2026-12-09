// models is the one list column the fixture schema leaves nullable, and the row decoder rejects a null there
pub(crate) const INSERT_ROTATING_KEY_SQL: &str = r#"INSERT INTO "LiteLLM_VerificationToken"
    ("token", "key_name", "key_alias", "user_id", "team_id", "spend", "total_spend", "auto_rotate", "rotation_interval", "rotation_count", "key_rotation_at", "last_rotation_at", "models")
    VALUES ($1, $2, $3, $4, $5, 0, 0, $6, $7, $8, $9, $10, ARRAY[]::TEXT[])"#;

// the deprecated rows the cleanup pass owns, with an explicit revoke instant
pub(crate) const INSERT_DEPRECATED_ROW_SQL: &str = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken"
    ("id", "token", "active_token_id", "revoke_at")
    VALUES ($1, $2, $3, $4)"#;

pub(crate) const ROTATION_SCHEDULE_SQL: &str = r#"SELECT "rotation_count", "last_rotation_at", "key_rotation_at"
    FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;

pub(crate) const DEPRECATED_TOKENS_SQL: &str =
    r#"SELECT "token" FROM "LiteLLM_DeprecatedVerificationToken" ORDER BY "token""#;
