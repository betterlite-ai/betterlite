#![cfg(test)]

pub(super) const TEAM_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, admins, members, members_with_roles, models, team_member_permissions)
VALUES ('research','Research',ARRAY[]::text[],ARRAY['ann','bob'],
        '[{"user_id":"ann","role":"user"},{"user_id":"bob","role":"user"}]'::jsonb,
        ARRAY['small','large'],ARRAY['/auto_router/manage']),
       ('foreign','Foreign',ARRAY[]::text[],ARRAY[]::text[],'[]'::jsonb,ARRAY['small'],ARRAY[]::text[]);
INSERT INTO "LiteLLM_TeamMembership" (team_id,user_id) VALUES ('research','ann'),('research','bob');
"#;

pub(super) const PROJECT: &str =
    r#"{"user_id":"ann","user_role":"internal_user","team_id":"research","project_id":"budget"}"#;

pub(super) const PROJECT_LIMIT: &str = r#"
INSERT INTO "LiteLLM_ProjectTable" (project_id,team_id,models,created_by,updated_by)
VALUES ('budget','research',ARRAY['small'],'seed','seed');
"#;

pub(super) const BOTH_TIERS: &str = r#"
INSERT INTO "LiteLLM_ProjectTable" (project_id,team_id,models,created_by,updated_by)
VALUES ('budget','research',ARRAY['small','large'],'seed','seed');
"#;

pub(super) const ORG_LIMIT: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
VALUES ('budget-org',100,'seed','seed');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,models,created_by,updated_by)
VALUES ('parent','Research Org','budget-org',ARRAY['small'],'seed','seed');
UPDATE "LiteLLM_TeamTable" SET organization_id='parent' WHERE team_id='research';
"#;

pub(super) const MEMBER_BUDGET: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id,allowed_models,created_by,updated_by)
VALUES ('ann-budget',ARRAY['small','large'],'seed','seed');
UPDATE "LiteLLM_TeamMembership" SET budget_id='ann-budget' WHERE user_id='ann';
"#;

pub(super) const NARROW_BUDGET: &str = r#"UPDATE "LiteLLM_BudgetTable" SET allowed_models=ARRAY['small'] WHERE budget_id='ann-budget'"#;
pub(super) const REVOKE_PERMISSION: &str = r#"UPDATE "LiteLLM_TeamTable" SET team_member_permissions=ARRAY[]::text[] WHERE team_id='research'"#;
pub(super) const REMOVE_MEMBER: &str =
    r#"UPDATE "LiteLLM_TeamTable" SET members_with_roles='[]'::jsonb WHERE team_id='research'"#;

pub(super) const LIMITED_KEY: &str =
    r#"{"user_id":"ann","user_role":"internal_user","team_id":"research","models":["small"]}"#;
pub(super) const BOB: &str =
    r#"{"user_id":"bob","user_role":"internal_user","team_id":"research"}"#;
pub(super) const ADMIN_PATCH: &str = r#"{"litellm_params":{"use_in_pass_through":false}}"#;

pub(super) const KEY_GROUP: &str = r#"{
    "user_id":"ann","user_role":"internal_user","team_id":"research",
    "models":["small"],"access_group_ids":["by-key"]
}"#;

pub(super) const GROUPS: &str = r#"
INSERT INTO "LiteLLM_AccessGroupTable" (access_group_id,access_group_name,access_model_names)
VALUES ('by-team','Team tiers',ARRAY['large']),('by-key','Key tiers',ARRAY['large']);
UPDATE "LiteLLM_TeamTable" SET models=ARRAY['small'], access_group_ids=ARRAY['by-team']
WHERE team_id='research';
"#;

pub(super) const MEMBER_CREATE: &str = r#"{
    "model_name":"advisor",
    "model_info":{"team_id":"research"},
    "litellm_params":{
        "model":"auto_router/complexity_router",
        "complexity_router_default_model":"small",
        "complexity_router_config":{
            "tiers":{"SIMPLE":["small"],"MEDIUM":["small"],"COMPLEX":["large"],"REASONING":["large"]},
            "classifier_type":"heuristic","default_model":"small"
        }
    }
}"#;
pub(super) const MEMBER_PATCH: &str =
    r#"{"litellm_params":{"complexity_router_default_model":"large"}}"#;
pub(super) const ANN: &str =
    r#"{"user_id":"ann","user_role":"internal_user","team_id":"research"}"#;
