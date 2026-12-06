pub const PINNED_TABLES_SQL: &str = r#"CREATE TABLE "LiteLLM_ProxyModelTable" (
    model_id TEXT PRIMARY KEY,
    litellm_params JSONB NOT NULL
);
CREATE TABLE "LiteLLM_CredentialsTable" (
    credential_name TEXT PRIMARY KEY,
    credential_values JSONB
);
"#;
