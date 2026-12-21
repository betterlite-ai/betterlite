INSERT INTO "LiteLLM_SkillsTable"
    (skill_id, file_content, created_at, created_by, updated_at, updated_by)
SELECT 'discovery-limit-' || lpad(ordinal::text, 4, '0'), $1,
       timestamp '2025-01-01' + ordinal * interval '1 second',
       'alice', timestamp '2025-01-02', 'alice'
FROM generate_series(0, 1000) AS series(ordinal);
