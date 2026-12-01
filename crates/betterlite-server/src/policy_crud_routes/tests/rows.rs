use super::support::TestDatabase;

pub(crate) struct PolicySeed<'a> {
    pub(crate) policy_id: &'a str,
    pub(crate) policy_name: &'a str,
    pub(crate) version_status: &'a str,
    pub(crate) created_at: &'a str,
    pub(crate) inherit: Option<&'a str>,
    pub(crate) guardrails_add: &'a [&'a str],
    pub(crate) guardrails_remove: &'a [&'a str],
    pub(crate) pipeline: Option<&'a str>,
}

pub(crate) const fn policy_seed<'a>(policy_id: &'a str, policy_name: &'a str) -> PolicySeed<'a> {
    PolicySeed {
        policy_id,
        policy_name,
        version_status: "production",
        created_at: "2024-01-01 00:00:00",
        inherit: None,
        guardrails_add: &[],
        guardrails_remove: &[],
        pipeline: None,
    }
}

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

fn sql_array(values: &[&str]) -> String {
    let items = values
        .iter()
        .map(|value| format!("'{value}'"))
        .collect::<Vec<_>>();
    format!("ARRAY[{}]::TEXT[]", items.join(","))
}

pub(crate) async fn insert_policy_row(database: &TestDatabase, seed: &PolicySeed<'_>) {
    let inherit = seed
        .inherit
        .map_or_else(|| "NULL".to_owned(), |name| format!("'{name}'"));
    let pipeline = seed
        .pipeline
        .map_or_else(|| "NULL".to_owned(), |json| format!("'{json}'::jsonb"));
    let sql = format!(
        r#"INSERT INTO "LiteLLM_PolicyTable" ("policy_id", "policy_name", "version_number",
    "version_status", "is_latest", "inherit", "guardrails_add", "guardrails_remove", "condition",
    "pipeline", "created_at", "updated_at")
VALUES ('{}', '{}', 1, '{}', TRUE, {}, {}, {}, '{{}}'::jsonb, {}, '{}', '{}')"#,
        seed.policy_id,
        seed.policy_name,
        seed.version_status,
        inherit,
        sql_array(seed.guardrails_add),
        sql_array(seed.guardrails_remove),
        pipeline,
        seed.created_at,
        seed.created_at
    );
    database.execute(&sql).await;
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
