INSERT INTO "LiteLLM_SearchToolsTable"
    ("search_tool_id", "search_tool_name", "litellm_params", "search_tool_info", "created_at", "updated_at")
VALUES
    ('search-tool-shared', 'shared',
     '{"search_provider": "tinyfish", "api_key": "sk-tinyfish-database-shared"}'::jsonb,
     '{"description": "Shared tool stored in the database"}'::jsonb,
     timestamp '2025-01-01 00:00:00', timestamp '2025-01-01 00:00:00'),
    ('search-tool-db-only', 'db-only',
     '{"search_provider": "tinyfish", "api_key": "sk-tinyfish-database-only"}'::jsonb,
     '{"description": "Tool only the database holds"}'::jsonb,
     timestamp '2025-01-02 00:00:00', timestamp '2025-01-02 00:00:00');
