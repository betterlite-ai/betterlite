# Model pages

Models + Endpoints, Router Settings, the AI Hub, the Playground, the API Playground and the `/ui/chat` app are the retained LiteLLM screens, with `patches/80-model-forms.patch` and `patches/81-chat-keys.patch` taking out the paid-tier gates on the Team-BYOK switch and on key rotation. The browser tests in `tools/dashboard-browser/tests/dashboard_model_pages.rs` drive them against the real binary on one Postgres database. Nothing in this folder registers a route: each request below belongs to the task that owns its HTTP contract, and the oracle cases of that task compare it with LiteLLM.

## Page-to-case map

| Page | Requests the browser walk sends | Oracle cases |
| --- | --- | --- |
| Add Model | `/public/providers/fields`, `POST /health/test_connection`, `POST /model/new` with and without `model_info.team_id` | `tools/oracle/cases/ui/model-forms` (B9691) |
| Deployed Models | `/v2/model/info` with `search` and `teamId`, `/model/{id}/update` for the pause switch and the price edit, `POST /health/test_connection` from the detail, `POST /model/delete` | `tools/oracle/cases/ui/model-deployments` (B9690); the delete is B838's |
| LLM Credentials | `POST /credentials`, `/credentials`, `DELETE /credentials/{name}` | `model-deployments/credentials-tab-crud.yaml` (B9690) |
| Health Status | `/health?model_id=`, `/health/latest` | B9690 |
| Price Data Reload | `POST /reload/model_cost_map`, `POST` and `DELETE /schedule/model_cost_map_reload`, its `/status` read | B8676 |
| Model Access Group Budgets | `/access_group/list`, `PUT` and `DELETE /access_group/{name}/budget` | `model-deployments/access-group-budget-set-clear.yaml` (B9690) |
| Auto-Routers | `POST /auto_router/test_routing`, `POST /auto_router/validate_complexity_router_config`, `POST /model/new`, `/model/{id}/update`, `POST /model/delete` | `model-forms/tier-connection-tests.yaml` and `classifier-default-and-assembled-prompt.yaml` (B9691) |
| Router Settings, Model Retry Settings, Model Group Alias | `/router/settings`, `/router/fields`, `/get/config/callbacks`, `POST /config/update` for the strategy, the routing groups, `retry_policy` and `model_group_alias` | `tools/oracle/cases/ui/routing-settings` (B9692) |
| AI Hub | `/model_group/info`, `POST /model_group/make_public`, `/public/model_hub` without a session | `tools/oracle/cases/ui/model-hub` (B9693) |
| Playground | `/chat/completions` streamed, two `/responses` turns, two `/chat/completions` from Compare, `POST /utils/test_policies_and_guardrails`, the agent's `POST /model/new`, `/chat/completions` and `POST /model/delete` | `tools/oracle/cases/ui/playground` (B9694) |
| API Playground | `POST /utils/transform_request` | `playground/transform-request.yaml` (B9694) |
| `/ui/chat` | `/model_group/info`, two streamed `/responses` turns, `/key/list`, `POST /key/{key}/regenerate`, `/spend/logs/ui`, `/user/daily/activity/aggregated` | `tools/oracle/cases/ui/chat-app` (B9695) |

## Browser tests

`model_pages_round_trip` signs in through the real `/v2/login` form with `UI_USERNAME` and `UI_PASSWORD` and runs one Playwright run per spec, in this order, so each page reads what the one before saved.

`models.spec.ts` creates a credential that points at the mock, adds `browser-added` with inline credentials and a model access group, and adds `browser-team` as a Team-BYOK model of the seeded Research team through that credential. Both forms run Test Connect first. It finds the first model by name search and the second through the team picker, sets a 2 and 8 per million price and clears it again, runs Test Connection from the detail, and pauses and resumes the model from the table. Then it runs a health check on `browser-model`, reloads the price data, schedules a reload every 6 hours and cancels it, and sets and clears the budget of `browser-group`. Last it deletes both models and the credential.

`routing.spec.ts` builds a complexity auto-router with `browser-model` in every tier, routes a test prompt through it before saving, adds `browser-compare` to its simple tier from the detail and deletes it from the list. It saves `least-busy` as the routing strategy, a routing group, a rate limit retry count of 4 and an alias, reloads the pages to read all of them back, and deletes the routing group again.

`hub.spec.ts` makes `browser-model` public on the AI Hub, then opens `/ui/model_hub_table` in a new browser context with no cookie and finds the name in both the `/public/model_hub` answer and the table. The pinned dashboard has no control for `enable_public_model_hub`, and the sessionless table reads `/public/model_hub` without it, so the walk never sets that field.

`playground.spec.ts` streams a chat reply, sends two Responses turns, sends one prompt to both Compare panels, runs a compliance quick test that the configured `blocked-words` guardrail blocks, transforms a request and checks that its provider URL is the mock and that nothing reached the mock, then creates an agent, chats with it and deletes it.

The same test restarts the binary with `SERVER_ROOT_PATH=/gateway` and runs `prefixed.spec.ts`: the model table search and a streamed playground chat, with every dashboard request under `/gateway`. The playground SDK takes its base URL from the discovered proxy base and its calls carry no `/v1` prefix, so this is the pass that catches a route missing under the prefix.

`model_pages_member_scope` starts on a fresh database. The admin turns on the Chat page in the UI Settings tab, adds one model and invites an internal user, who sets a password on the onboarding form as the management tests do. That user sees "Your Models" with no Add Model tab, and the same session's pause `PATCH` on the admin's model gets the server's 403. It creates its own key, sends two turns in `/ui/chat`, rotates the key with no paid claim, and finds both turns on the Logs tab and in the Usage totals. The proxy writes spend rows and daily totals in batches, so those two panels are reread for up to two minutes.

Run them with:

    bash tools/dashboard/browser-check.sh --test dashboard_model_pages

## Provider mock

`tools/dashboard/browser/model-pages/provider.ts` listens on the port the support module gives every gateway as `OPENAI_API_BASE`. It answers `/v1/chat/completions` plain or as a stream of two chunks, `/v1/responses` plain or as the created, delta and completed events, `/v1/embeddings` with one three-number vector and `/v1/images/generations` with one 1x1 PNG, all with fixed bodies. Each spec starts it before its first test and closes it after the last. The configured models carry no `api_base`, and the forms point their models at the same port, so no call leaves the test machine. The walk itself sends no embeddings or image request; those answers are there for a playground run in those modes, and realtime, audio and image edits stay with their HTTP cases in `tools/oracle/cases/ui/playground`.

The support module sets `LITELLM_LOCAL_MODEL_COST_MAP=True` for every gateway. With that flag the reload adopts the bundled cost map and never fetches `LITELLM_MODEL_COST_MAP_URL`, in betterlite (`crates/betterlite-models/src/reload.rs`) as in [LiteLLM](https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/get_model_cost_map.py#L380-L386). Nothing reaches GitHub, and the test needs no cost map server of its own.

## Fixture

The database holds the admin login row and the Research team. Every model, credential, router, setting, agent, user and key comes from the forms. The configuration has two chat models, `browser-model` and `browser-compare`, the `blocked-words` content filter, `store_model_in_db: true` so the forms can write deployments, and `password_policy_check_breached_passwords: false`, since the breach check calls a public API. No page request is fulfilled in the browser and no row is seeded after a write.

The Model Insights page is not walked here: B8272 builds its routes and B075 proves them and walks the page.
