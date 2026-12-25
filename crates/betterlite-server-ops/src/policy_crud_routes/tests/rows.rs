use super::support::{TestDatabase, sql_array};

pub(crate) struct PolicySeed<'seed> {
    pub(crate) policy_id: &'seed str,
    pub(crate) policy_name: &'seed str,
    pub(crate) version_status: &'seed str,
    pub(crate) created_at: &'seed str,
    pub(crate) inherit: Option<&'seed str>,
    pub(crate) guardrails_add: &'seed [&'seed str],
    pub(crate) guardrails_remove: &'seed [&'seed str],
    pub(crate) pipeline: Option<&'seed str>,
}

pub(crate) const fn policy_seed<'seed>(
    policy_id: &'seed str,
    policy_name: &'seed str,
) -> PolicySeed<'seed> {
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
