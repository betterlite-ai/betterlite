# Analytics pages

Request Logs, Lens traces, Usage, Old Usage, Cost Tracking, Cost Optimization and the CloudZero settings tab are the retained LiteLLM screens. The browser tests in `tools/dashboard-browser/tests/dashboard_analytics_pages.rs` drive them against the real binary on one Postgres database. Nothing in this folder registers a route: each request below belongs to the task that owns its HTTP contract, and the oracle cases of that task compare it with LiteLLM.

## Page-to-owner map

| Page | Requests the browser walk sends | HTTP owner |
| --- | --- | --- |
| Request Logs | `/spend/logs/ui` (default page, custom window, `search`, `request_id` deep link), `/spend/logs/ui/{id}` with the window start, `/spend/logs/session/ui` | B8662 mounts the routes, B9741 holds the cases in `tools/oracle/cases/ui/logs` |
| Audit Logs tab | none: the patch shows a status message and sends no `/audit` | B9741 (`audit-unavailable.yaml`, `patches/50-log-pages.patch`) |
| Lens traces | `GET /v1/traces`, answered 501 | B9741 (`trace-page-disabled-queries.yaml`) |
| Usage | `/{entity}/daily/activity/aggregated` for user, team, tag, organization, customer and agent, `team_ids` filter, `/key/info` from the top key, `/user/daily/activity/export` as CSV and JSON | B9742 |
| Usage chat | `POST /usage/ai/chat` as server-sent events, with one tool call to the mock provider | B074 |
| Old Usage | `/global/spend/logs`, `/global/spend/keys?limit=5`, `POST /global/spend/end_users` with and without a key | B8662 for the mount, B9742 for the cases |
| Cost Tracking | `POST /cost/estimate`, `PATCH /config/cost_discount_config`, `PATCH /config/cost_margin_config`, `PATCH /config/block_requests_for_models_without_pricing` and their reads | B9743 |
| Cost Optimization | aggregate with `include_current_utc_day=true`, `/cost_optimization/prompt_caching/requests` with a filter, `/config/field/update` and `/config/field/delete`, `/auto_router/shadow_eval` | B9743 |
| CloudZero | `/cloudzero/settings`, `POST /cloudzero/init` | B073 for the routes, B9743 for the proxy-base fix |

Until those tasks merge, the walk fails on the first missing route. That is the intended order: this task adds the integration check, and each owner turns its part green.

## Browser tests

`analytics_pages_round_trip` signs in as the admin and runs three specs in Africa/Lagos. That zone stays at UTC+1 all year, so the usage pages send `timezone=-60` and the log window has the same UTC offset on any date.

`logs.spec.ts` finds today's seeded call in the default list, switches to a custom window on 2026-07-23 and checks that the grouped list shows one row for `sess-one` and one for `two-x`. It opens the session drawer, reads both calls with their messages and token counts, follows the second call's deep link, and searches by request id. A deep link survives a reload. The Audit Logs tab must show "Audit log history is unavailable in this build." with no request and no paid-tier text. The traces tab must turn the real 501 into its setup card.

`usage.spec.ts` reads the 13.00 total over 2026-01-14 to 2026-01-16, opens the top key, walks the six entity views and filters Team A down to 4.00. It downloads the daily CSV and the per-model JSON export and reads the seeded days and models out of the files. Old Usage loads its spend summaries and filters customers by a key. The usage chat test starts a local OpenAI mock on the port the Rust test reserved and passed in as `OPENAI_API_BASE`. The mock answers the first call with a `get_usage_data` tool call and streams the answer to the follow-up. The spec checks the event order (status, tool running and complete, status, two chunks, done), the tool label and window the panel shows, and the two calls the mock received.

`cost.spec.ts` prices `ui-model` in the calculator before any discount exists: 1000 input and 500 output tokens cost 0.002 and 0.004, the request counts go out as null, and 30 requests a month cost 0.18. Then it saves a 5% OpenAI discount, a 10% margin and the unpriced-model switch and reads all three back after a reload. It creates a CloudZero integration with dummy credentials and checks that the reload shows the connection id but never the key. Last it walks the cost optimization tabs and saves and clears the prompt caching settings.

`analytics_pages_prefixed_viewer` restarts the binary with `SERVER_ROOT_PATH=/gateway` and `litellm_key_header_name: X-Betterlite-Key`, then runs `prefixed.spec.ts`. The admin opens CloudZero and a log deep link, and every management fetch must go under `/gateway`, carry `X-Betterlite-Key` and no `Authorization` header. The admin then invites an admin viewer and creates a reset link for `u-two`. The viewer sees the calculator but no discount or unpriced controls, and the proxy refuses its discount write with 401 or 403. `u-two` claims the reset link with "Reset Password", sees only `two-x` in the July window and a 9.00 usage total.

Run them with:

    bash tools/dashboard/browser-check.sh --test dashboard_analytics_pages

## Fixture

`dashboard_analytics_pages/fixture.rs` and `daily.rs` seed every row the pages read through the postgres fixture crate before the binary starts, and every later write goes through the browser. Two internal users own one key each. The request logs hold `one-a` and `one-b` in session `sess-one`, `two-x` for `u-two` and `recent-one` stored at seed time. The daily table holds u-one's 1.25 and 2.75 on `ui-model` and `ui-review`, u-two's 9.00 with one failed request, and 4.00 each for Team A and `tag-a`. B9742's cases can reuse these values, so both sides read the same numbers.

## Limits

The pinned OSS proxy has no audit list handler, so the audit tab stays unavailable instead of advertising a subscription. Lens traces need ClickHouse in LiteLLM, and the pinned proxy [answers 501 without a trace receiver](https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/tracing_runtime.py#L17-L23). betterlite has no trace storage, so the test checks the setup state only. The Usage page imports a CloudZero export modal but never opens it at the pin, so the test reaches CloudZero through the logging and alerts settings tab and never starts an export, since an export would deliver data to a real service. The usage chat mock runs on the test machine, so no provider key or network call is involved.
