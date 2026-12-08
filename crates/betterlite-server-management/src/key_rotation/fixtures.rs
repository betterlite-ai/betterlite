pub use crate::key_regenerate::fixtures::{
    DELETED_TABLE_SQL, DEPRECATED_TABLE_SQL, TOKEN_ALTERS_SQL,
};

// a row the due select can pick up: auto_rotate on, an interval, and a schedule instant that may be null
pub const INSERT_ROTATING_KEY_SQL: &str = r#"INSERT INTO "LiteLLM_VerificationToken"
    ("token", "key_name", "key_alias", "user_id", "team_id", "spend", "total_spend", "auto_rotate", "rotation_interval", "rotation_count", "key_rotation_at", "last_rotation_at")
    VALUES ($1, $2, $3, $4, $5, 0, 0, $6, $7, $8, $9, $10)"#;

// the deprecated rows the cleanup pass owns, with an explicit revoke instant
pub const INSERT_DEPRECATED_ROW_SQL: &str = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken"
    ("id", "token", "active_token_id", "revoke_at")
    VALUES ($1, $2, $3, $4)"#;

pub const ROTATION_SCHEDULE_SQL: &str = r#"SELECT "rotation_count", "last_rotation_at", "key_rotation_at"
    FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;

pub const DEPRECATED_TOKENS_SQL: &str =
    r#"SELECT "token" FROM "LiteLLM_DeprecatedVerificationToken" ORDER BY "token""#;
