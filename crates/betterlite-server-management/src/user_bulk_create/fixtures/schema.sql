CREATE TABLE "LiteLLM_UserTable" (
  user_id TEXT PRIMARY KEY, user_email TEXT, user_alias TEXT, user_role TEXT,
  team_id TEXT, max_budget DOUBLE PRECISION, spend DOUBLE PRECISION NOT NULL DEFAULT 0,
  models TEXT[] DEFAULT ARRAY[]::TEXT[], metadata JSONB, max_parallel_requests INTEGER,
  tpm_limit BIGINT, rpm_limit BIGINT, budget_duration TEXT, budget_reset_at TIMESTAMP(3),
  allowed_cache_controls TEXT[] DEFAULT ARRAY[]::TEXT[], sso_user_id TEXT,
  object_permission_id TEXT, teams TEXT[] DEFAULT ARRAY[]::TEXT[], model_max_budget JSONB,
  updated_at TIMESTAMP(3)
);
CREATE TABLE "LiteLLM_TeamTable" (
  team_id TEXT PRIMARY KEY, members_with_roles JSONB NOT NULL DEFAULT '[]',
  metadata JSONB DEFAULT '{}', default_team_member_models TEXT[], updated_at TIMESTAMP(3)
);
CREATE TABLE "LiteLLM_BudgetTable" (budget_id TEXT PRIMARY KEY);
CREATE TABLE "LiteLLM_TeamMembership" (
  user_id TEXT NOT NULL, team_id TEXT NOT NULL, budget_id TEXT,
  PRIMARY KEY (user_id, team_id)
);
CREATE TABLE "LiteLLM_ObjectPermissionTable" (
  object_permission_id TEXT PRIMARY KEY DEFAULT gen_random_uuid()::TEXT,
  mcp_servers TEXT[] DEFAULT ARRAY[]::TEXT[], mcp_access_groups TEXT[] DEFAULT ARRAY[]::TEXT[],
  mcp_tool_permissions JSONB, vector_stores TEXT[] DEFAULT ARRAY[]::TEXT[],
  agents TEXT[] DEFAULT ARRAY[]::TEXT[], agent_access_groups TEXT[] DEFAULT ARRAY[]::TEXT[],
  models TEXT[] DEFAULT ARRAY[]::TEXT[], mcp_toolsets TEXT[] DEFAULT ARRAY[]::TEXT[],
  blocked_tools TEXT[] DEFAULT ARRAY[]::TEXT[], search_tools TEXT[] DEFAULT ARRAY[]::TEXT[],
  mcp_tool_search_enabled BOOLEAN, skills TEXT[] DEFAULT ARRAY[]::TEXT[]
);
CREATE TABLE "LiteLLM_MCPServerTable" (server_id TEXT PRIMARY KEY, server_name TEXT, alias TEXT);
CREATE FUNCTION refuse_roster() RETURNS trigger AS $$
BEGIN RAISE EXCEPTION 'roster refused'; END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER refusal BEFORE UPDATE ON "LiteLLM_TeamTable"
FOR EACH ROW WHEN (OLD.team_id = 'bad') EXECUTE FUNCTION refuse_roster();
