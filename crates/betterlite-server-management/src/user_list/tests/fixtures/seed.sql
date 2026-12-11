INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "user_role", "teams", "sso_user_id", "created_at") VALUES
('Alpha', 'one@example.com', 'internal_user', ARRAY['team-a',''], 'sso-a', '2024-01-03'),
('alpha-tail', NULL, 'internal_user', ARRAY['team-b'], 'sso-b', '2024-01-02'),
('Beta', '', 'proxy_admin_viewer', ARRAY[]::text[], NULL, '2024-01-01');
INSERT INTO "LiteLLM_BudgetTable" ("budget_id","created_by","updated_by") VALUES ('org-a','test','test');
INSERT INTO "LiteLLM_OrganizationTable" ("organization_id","organization_alias","budget_id","created_by","updated_by") VALUES ('org-a','Organization A','org-a','test','test');
INSERT INTO "LiteLLM_OrganizationMembership" ("user_id","organization_id","user_role") VALUES ('Alpha','org-a','internal_user');
INSERT INTO "LiteLLM_TeamTable" ("team_id") VALUES ('team-a'),('litellm-dashboard');
INSERT INTO "LiteLLM_VerificationToken" ("token","user_id","team_id","blocked","expires") VALUES
('normal','Alpha',NULL,false,NULL),
('blocked','Alpha',NULL,true,NULL),
('expired','Alpha','team-a',false,'2000-01-01'),
('master','Alpha',NULL,false,NULL),
('ui','Alpha','litellm-dashboard',false,NULL),
('unrelated','Beta',NULL,false,NULL);
