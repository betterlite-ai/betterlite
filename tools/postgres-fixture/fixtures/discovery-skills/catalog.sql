INSERT INTO "LiteLLM_SkillsTable"
    (skill_id, display_title, description, file_content, created_at, created_by, updated_at, updated_by)
SELECT id, title, summary, upload, timestamp '2025-01-01' + ordinal * interval '1 second',
       creator, timestamp '2025-01-02', creator
FROM (VALUES
    (0, 'first',       'alice', 'First title',  'Overridden',    $1::bytea),
    (1, 'no-content',  'bob',   NULL,           NULL,            NULL),
    (2, 'title',       'alice', 'Title Only',   NULL,            $2::bytea),
    (3, 'second',      'bob',   'Second title', ' Stored text ', $3::bytea),
    (4, 'invalid',     'alice', NULL,           NULL,            $4::bytea),
    (5, 'id-only',     'bob',   NULL,           NULL,            $2::bytea),
    (6, 'third',       'alice', NULL,           NULL,            $5::bytea),
    (7, '!!!',         'bob',   '...',          NULL,            $6::bytea),
    (8, 'no-manifest', 'alice', NULL,           NULL,            $7::bytea),
    (9, 'long',        'bob',   NULL,           NULL,            $8::bytea)
) AS catalog(ordinal, id, creator, title, summary, upload);
