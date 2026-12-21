CREATE TABLE IF NOT EXISTS "LiteLLM_SkillsTable" (
    skill_id text PRIMARY KEY,
    display_title text,
    description text,
    instructions text,
    source text NOT NULL DEFAULT 'custom',
    latest_version text,
    file_content bytea,
    file_name text,
    file_type text,
    metadata jsonb DEFAULT '{}',
    created_at timestamp(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    created_by text,
    updated_at timestamp(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_by text
);
