use super::support::{TestDatabase, sql_array};

pub(crate) struct AttachmentSeed<'a> {
    pub(crate) attachment_id: &'a str,
    pub(crate) policy_name: &'a str,
    pub(crate) created_at: &'a str,
    pub(crate) teams: &'a [&'a str],
    pub(crate) priority: Option<i32>,
    pub(crate) default: bool,
}

pub(crate) const fn attachment_seed<'a>(
    attachment_id: &'a str,
    policy_name: &'a str,
) -> AttachmentSeed<'a> {
    AttachmentSeed {
        attachment_id,
        policy_name,
        created_at: "2024-01-01 00:00:00",
        teams: &[],
        priority: None,
        default: false,
    }
}

pub(crate) async fn insert_attachment_row(database: &TestDatabase, seed: &AttachmentSeed<'_>) {
    let priority = seed
        .priority
        .map_or_else(|| "NULL".to_owned(), |value| value.to_string());
    let sql = format!(
        r#"INSERT INTO "LiteLLM_PolicyAttachmentTable" ("attachment_id", "policy_name", "scope",
    "teams", "keys", "models", "tags", "priority", "is_default", "created_at", "updated_at")
VALUES ('{}', '{}', NULL, {}, ARRAY[]::TEXT[], ARRAY[]::TEXT[], ARRAY[]::TEXT[], {}, {}, '{}', '{}')"#,
        seed.attachment_id,
        seed.policy_name,
        sql_array(seed.teams),
        priority,
        seed.default,
        seed.created_at,
        seed.created_at
    );
    database.execute(&sql).await;
}
