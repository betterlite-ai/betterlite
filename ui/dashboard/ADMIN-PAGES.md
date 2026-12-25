# Management pages

The six access-control pages (Virtual Keys, Teams, Projects, Internal Users, Organizations and Access Groups) are the retained LiteLLM screens with the reviewed patches in `patches/40-key-pages.patch`, `41-team-pages.patch`, `43-organization-pages.patch` and `44-project-availability.patch`. They call the proxy's own management routes, so every request below is answered by a betterlite handler that already has an owner. Nothing in this folder registers a route.

## Page-to-case map

Each page's exact requests are compared with LiteLLM in the oracle cases listed here. The browser tests in `tools/dashboard-browser/tests/dashboard_admin_pages.rs` then drive the compiled screens against the real binary on one Postgres database and check that the same requests complete and their results survive a refresh.

| Page | Requests the browser walk sends | Oracle cases |
| --- | --- | --- |
| Virtual Keys | `/key/list`, `/openapi.json` for the advanced form, `/key/generate`, `/key/info`, `/key/update`, `/key/block`, `/key/unblock`, `/key/{key}/reset_spend`, `/key/{key}/regenerate`, `/key/delete`, `/key/list?status=deleted` | `tools/oracle/cases/ui/keys` |
| Teams | `/v2/team/list`, `/team/new`, `/team/info`, `/team/update`, `/team/member_add`, `/team/member_update`, `/team/member_delete`, paged `/team/list` for the CSV export, `/team/delete`, `/v2/team/list?status=deleted` | `tools/oracle/cases/ui/teams` |
| Internal Users | `/user/list` with and without `search`, `/user/available_roles`, `/user/new`, `/invitation/new`, `/v2/user/info`, `/user/update`, `/user/delete`, `/user/filter/ui` from the member dialog | none on main yet: B9732 adds `tools/oracle/cases/ui/users` |
| Organizations | `/organization/list`, `/organization/new`, `/organization/info`, `PATCH /v2/organization/{id}`, `DELETE /organization/delete` | `tools/oracle/cases/ui/organizations` |
| Access Groups | `GET` and `POST /v1/access_group`, `GET`, `PUT` and `DELETE /v1/access_group/{id}` | `tools/oracle/cases/ui/access-projects` |
| Projects | `/project/list`, `/project/info` | `tools/oracle/cases/ui/access-projects` |

The shared selectors these forms read (team, organization, model and access-group pickers, and `/sso/get/ui_settings` for the invitation link) get their cases from B9735, which is not on main yet.

## Browser tests

`management_pages_round_trip` signs in through the real `/v2/login` form with `UI_USERNAME` and `UI_PASSWORD`, then works through `tools/dashboard/browser/admin-pages/round-trip.spec.ts`. It opens the six pages from the sidebar, creates a user without mail and reads its invitation dialog, creates an organization, a team in it, an access group and a key with the team and access-group grants. It opens the advanced section of the key form, which builds its fields from the served OpenAPI schema. It edits a name and clears a nullable budget or description on each detail, refreshes and checks the stored values and the team and key labels the details resolve. It adds, promotes and removes a team member, exports the teams as CSV, searches the user table, then blocks, unblocks, resets, regenerates and deletes the key and finds it on the deleted keys tab. Last it deletes the access group, the team, the user and the organization in that order and finds the team on the deleted teams tab.

`management_pages_scoped_roles` creates two teams and invites a team admin, an unrelated internal user and an admin viewer through the same forms. Each identity opens its invitation link, sets its password on the retained onboarding form (`/onboarding/get_token`, then `/onboarding/claim_token`), signs out and signs in again with that password. The test then checks what each role sees and which write controls are missing, and sends one write through the same session that the proxy must refuse with 401 or 403. A hidden button proves nothing about authorization, so the refused write is the real check. The same test restarts the binary with `SERVER_ROOT_PATH=/gateway` and `litellm_key_header_name: X-Betterlite-Key` and runs `prefixed.spec.ts`. That spec opens the six pages, creates an access group, checks that the create went out under the discovered header with no `Authorization` header, and reads the group back after a refresh. Then the admin viewer claimed in the root run signs in on the same database, reads the team list under `X-Betterlite-Key` with no create control, and sends one access-group create under that header that the proxy must refuse with 401 or 403.

Both tests seed only the admin login row. The configuration has one local model and turns off `general_settings.password_policy_check_breached_passwords`, since the breach check calls a public API. Local password rules stay on, so the test password meets them. Every mutation goes through the browser, and every answer comes from the binary: no route fulfillment, mock service worker or seeded post-mutation rows.

Run them with:

    bash tools/dashboard/browser-check.sh --test dashboard_admin_pages

## Projects

Project routes have no MIT implementation in LiteLLM, since the pinned proxy imports them only from its enterprise package. betterlite answers `/project/list` and `/project/info` with 404. The project patch turns that 404 into the alert "Project management is unavailable in this build", with no Retry button, no Create Project button and no team or key reads after it. Any other status, a 403 or a transient error, keeps the upstream message and its Retry button, so an outage never reads as a missing feature. B9734's component tests cover that branch; the browser walk can only reach the 404.

## Organizations

The organization pages and the native key controls need no paid-tier claim. The organization patch drops the `premiumUser` guard from the list and info hooks and the enterprise notice from the panel, and the browser walk creates, edits and deletes an organization with a session that carries no premium claim.

## OpenAPI schema

The advanced section of the Create New Key form reads `components.schemas.GenerateKeyRequest` from the public `/openapi.json` and renders one field per property. The key generate route owns that schema: `crates/betterlite-server/src/routes/key_management/openapi.rs` builds GenerateKeyRequest and the seven models and enums it references (AllowedVectorStoreIndexItem, BudgetLimitEntry, LiteLLMKeyType, LiteLLM_ObjectPermissionBase, RetryPolicy, RoutingGroup, UpdateRouterConfig) the way pydantic writes them, and the served document adds them to its components. The schema is not copied into the dashboard, and `/openapi.json` is registered once. The round-trip walk opens Optional Settings, then Advanced Settings, checks that the served document carries the schema and that the Soft Budget and Send Invite Email fields render with no form error.
