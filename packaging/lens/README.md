# Lens worker

Lens reviews recorded agent activity and saves findings that link back to exact evidence. The proxy serves the Lens API under `/lens`, and a separate background process, `betterlite-lens-worker`, runs the analysis. This folder holds the worker image, its Compose files and their offline checks.

## Deployment status

PostgreSQL and a configured model are not enough to analyze activity with this release. They let you create lenses, register workers, queue scans and run the worker protocol, but the proxy has no ClickHouse store for Lens yet, even when `CLICKHOUSE_URL` and `general_settings.tracing` are set. Lens storage is unavailable until a release adds that store.

With no store, the routes that need activity answer like this:

- `GET /lens/activity/available` answers `{"traces": false, "requests": false}`.
- `GET /lens/agents` answers an empty list, and `GET /lens` reports `"tracing_enabled": false`.
- `POST /lens/preview/sample`, the worker's sample read and the evidence reads that reach stored content answer HTTP 501. The body is a JSON `detail` message with no OpenAI `type`, `param` or `code` fields.

Earlier failures still come first. A missing or wrong credential, a missing database or an execution outside the scan's sample gets its own status before any storage read. So a worker that claims a scan today gets the 501 on its sample read and saves the scan as failed with "Reading trace data failed (HTTP 501)".

The upstream Lens design needs `CLICKHOUSE_URL` for the tracing store and a separate SELECT-only `CLICKHOUSE_READER_URL` for Lens reads. Plan for both in a tracing deployment, but setting them alone does not lift the limitation above.

Two other answers point at setup problems, not at analysis. Lens routes that read or write records, and every worker route, answer 503 when the proxy has no PostgreSQL connection. A worker that authenticates but claims with a protocol version other than 2 gets 409, so recreate it from an image built from the same release as the proxy.

## Start a worker

The worker is the `betterlite-lens-worker` binary in a small image. It needs outbound access to the proxy and nothing else: no inbound ports, no database access, no provider credentials and no GPU. It runs one scan at a time and can serve every lens its credential reaches. For more throughput, start another worker with its own credential.

These files sit beside this guide:

- [`packaging/lens/Dockerfile`](./Dockerfile) builds the binary with the pinned Rust toolchain and copies it into a minimal runtime image that runs as user 65532.
- [`packaging/lens/Dockerfile.dockerignore`](./Dockerfile.dockerignore) keeps the build context to the workspace manifests, `crates/` and `tools/`.
- [`packaging/lens/compose.yaml`](./compose.yaml) runs the worker with a read-only root filesystem, a memory-backed `/tmp`, no Linux capabilities and `no-new-privileges`.
- [`packaging/lens/compose.build.yaml`](./compose.build.yaml) adds a local build of that image, tagged `betterlite-lens-worker:local`.
- [`packaging/lens/tests/files.sh`](./tests/files.sh) and [`packaging/lens/tests/guide.sh`](./tests/guide.sh) check these files and this guide without Docker or a network.

The worker and Compose read these variables:

- `LITELLM_URL` is required. It is the proxy address as the container reaches it.
- `LENS_WORKER_TOKEN` is required. It is the token the proxy returned when you registered the worker.
- `LENS_WORKER_IMAGE` is required by Compose. It names the image to run, for example one you built from this repository and pushed to your own registry.
- `LENS_WORKER_TMP_SIZE` is optional and defaults to `1g`. It sizes the temporary storage that the worker's parallel reviews share.

The binary itself reads only the first two, and neither has a default. Build the image from this repository and push it to a registry your servers can pull from.

Register the worker before you start it. Pick the virtual key that pays for analysis: its secret stays on the proxy, and the worker only holds its own token. A proxy administrator registers the worker with the SHA-256 hash of that key:

```bash
ANALYSIS_KEY_ID="$(printf '%s' "$BILLING_KEY" | sha256sum | cut -d ' ' -f 1)"
curl "$LITELLM_URL/lens/workers/register" -H "Authorization: Bearer $LITELLM_API_KEY" \
  -H 'Content-Type: application/json' \
  -d "{\"analysis_key_id\": \"$ANALYSIS_KEY_ID\", \"name\": \"Lens worker 1\"}"
```

The answer carries `worker.id` and `token`. The proxy shows the token only this once, so put it straight into the environment file as `LENS_WORKER_TOKEN`. `PUT /lens/workers/{worker_id}/billing-key` with a new `analysis_key_id` moves the worker to another billing key, and `DELETE /lens/workers/{worker_id}` revokes it. Revoking a worker that still runs a scan answers 409, so cancel the scan or let it finish first.

Keep the environment file private, since the token works on its own:

```
LITELLM_URL=https://proxy.internal.example
LENS_WORKER_TOKEN=lens-replace-with-your-worker-token
LENS_WORKER_IMAGE=registry.internal.example/betterlite-lens-worker:your-tag
LENS_WORKER_TMP_SIZE=1g
```

Start the worker from the repository root:

```bash
docker compose --env-file /path/to/lens.env -f packaging/lens/compose.yaml up -d
```

To build and run a local image instead, set `LENS_WORKER_IMAGE` on the command line too. Compose reads `compose.yaml` before it applies the build file, so the base file still needs an image name:

```bash
LENS_WORKER_IMAGE=betterlite-lens-worker:local docker compose --env-file /path/to/lens.env \
  -f packaging/lens/compose.yaml -f packaging/lens/compose.build.yaml up -d --build
```

The worker keeps trace content in `/tmp` while it reviews and deletes it after each review. If that storage runs out, the scan fails, its temporary files go away and the worker stays available for other scans. It never cuts a review short without saying so. Raise `LENS_WORKER_TMP_SIZE` to fit your workload, and recreate running workers after you change the image or the mount.

The model calls a worker makes go through the selected key's normal authorization, so `allowed_ips` must allow the worker's address. When the worker reaches the proxy through a reverse proxy and you set `use_x_forwarded_for: true`, also set `mcp_trusted_proxy_ranges` to that reverse proxy's CIDRs and, for several hops, `mcp_xff_num_trusted_hops`. Lens reuses these settings. A forwarded address that arrives without a trusted hop is rejected, so a worker can't borrow an allowed address it doesn't have.

When the Lens dashboard page is installed (Observability, then Lens), its Set up analysis dialog registers the worker and prints a start command for you. The API steps above work without it.

## Configure a lens

A lens is a saved analysis setup. `source` picks agent runs (`traces`), single LLM requests (`requests`) or `both`. You can narrow the activity with `service` (the recorded OpenTelemetry `service.name`), `agent_name`, `team_id` and up to eight exact metadata `filters`. Filters combine with AND. Trace filters match attributes on the same span, request filters match logged metadata including caller metadata under `requester_metadata`, and `tag=value` matches request tags. Leave them all empty to cover every activity your credential can reach.

Describe the expected behavior in `context` and add optional `checks`, each with a unique `id` and an `instruction`. A lens needs a non-empty `context` or at least one enabled check. The check id `expected_behavior` is reserved for the context.

`lookback_hours` sets the window, `sample_percent` the share to review and `sample_size` an optional cap. 100 percent with no cap selects every matching execution. Percentage sampling uses a stable hash order, rounds up and applies the cap afterwards. `execution_ids` pins a scan to executions you picked from the preview. `model` names the analysis model, `concurrency` the number of parallel model calls and `monthly_budget` the spend limit for each calendar month in UTC.

The API defaults differ from the dashboard. A lens created through `POST /lens` without these fields gets `source: traces`, `lookback_hours: 24`, `interval_minutes: 15`, `sample_percent: 100`, `sample_size: null`, `concurrency: 8`, `monthly_budget: 100` and `enabled: true`, so it repeats every 15 minutes. The dashboard's setup creates a one-shot lens and repeats it only when you turn monitoring on. Creating a lens always queues a first scan, even with `enabled: false`.

`enabled` only controls scheduled scans. Pausing with `enabled: false` stops future scans and leaves the active one running, so cancel that one with `POST /lens/{lens_id}/cancel` if you need to. A run from `POST /lens/{lens_id}/runs` uses the saved settings straight away, including the lookback window and sampling. Each scan works out its window again, so overlapping windows can review the same activity twice. Create a second lens for a separate investigation instead of editing a running monitor.

## Read the results

Findings come in two kinds. Issues (`kind: issue`) need attention and carry a priority. Patterns (`kind: pattern`) record trends and good behavior that may need no fix. Each finding has a short description, an optional suggestion, a limitation that states its uncertainty and up to 20 evidence items. Every evidence item is an exact quote from one step of one execution, marked as support or counterexample. The proxy checks each quote against stored content before it saves the finding.

Each scan keeps its own findings, settings, selected executions, coverage and cost, so older scans stay readable. A scan's assessments list the checks that raised an issue or a pattern for each execution, and they mark the executions Lens could not assess. In the dashboard, the linked-run count on a finding includes cited counterexamples, so it is not a failure count.

To mark behavior as expected, dismiss the finding with a reason. The lens keeps that feedback and later scans read it, so the same accepted behavior does not come back as a new finding. Feedback does not change past evidence or excuse a different problem. Resolve a finding after you fix its cause. A resolved finding reopens only when new execution ids support the same pattern, and a dismissed one stays dismissed.

Coverage counts eligible, selected, screened, investigated, partial, inconclusive and unassessable executions. Findings describe what the sample showed, not rates across all traffic or proven causes. Long, missing, redacted or expired content limits what a scan can conclude.

## What a scan does

A scan covers executions received or updated inside the lookback window and ends two minutes before the scan was queued, so late spans can settle. Older rows with no receipt time count by their end time. A scan that overlaps an earlier one does not count the same execution id twice for a finding.

A trace is the set of spans that share one trace id within one team. Lens does not rebuild a conversation from unrelated trace ids. Requests are single LLM calls, and with `source: both` a request already linked to a recorded span by its response id is left out, so it is not counted twice.

The worker reviews the selected executions in parallel. The first reviewer gets a catalog of each execution's steps with task and outcome excerpts, and it can page through more original content when it is unsure. Large catalogs and large groups of observations go through bounded context windows, and every page stays reachable. Grouping keeps the supporting run ids in code, so a pattern seen thousands of times doesn't need the model to repeat thousands of ids. Investigators can page through supporting observations, other runs and original evidence.

There is no fixed cap on runs, spans, candidates or investigation turns. Repeated or empty evidence requests stop a stalled investigation, and context windows, the budget and model capacity bound the real work. The investigator has no shell, browser, code editing or production tools.

Every model answer must match a bounded JSON schema. An invalid answer gets one repair attempt under the same budget, and a second invalid answer fails the scan. All trace content sent for analysis reaches the configured model and its provider, so pick a model you trust with that content. It also needs JSON output support and known token prices.

## Operations and limits

PostgreSQL stores lenses, findings, worker credentials and the whole scan history. `GET /lens/{lens_id}/runs` returns that history in pages of 50 scans.

Workers poll every 10 seconds, and scheduled scans are queued when a worker polls. A claim takes a five-minute lease, and the worker renews it with a heartbeat every 30 seconds. If a worker disappears, another worker can claim the scan once the lease runs out. A scan gets at most three claims, and the next claim marks it failed with "Worker disconnected repeatedly". Scans of the same lens never overlap, and the next interval starts when a scan finishes. A queued or running scan keeps the settings it was queued with, and once its sample is frozen it keeps the same execution ids across retries. Edits apply to the next scan.

Cancelling a scan answers every later progress, model and result call of its worker with 409. A model call already in flight may still finish and cost money.

Before every model call, Lens reserves a cautious estimate against the lens's monthly budget. It checks the budget saved on the lens at that moment, even when the running scan was queued with an older one. A successful call then settles the reservation to the reported cost. An interrupted call keeps its reservation, because the provider may have charged for it. A scan stops when the next reservation would pass the limit, so it can stop with budget left over.

The selected virtual key's own budgets, model access and rate limits apply too. Analysis spend shows up under that key with Lens, scan and worker ids in the request metadata, and the analysis prompts and answers stay out of the spend logs. A worker with no billing key gets 409 on every claim until an administrator assigns one.

Lens needs ClickHouse for both sources. It does not rebuild sessions, promise exhaustive reviews, cache per-execution observations across scans or fix agent code. Trace content can change as late spans arrive, even though a scan's selected ids stay fixed. Have a person review findings before acting on them.

Proxy administrators create, change and run lenses, register workers and give feedback. Proxy admin viewers can read lenses, scans and findings. Other user and team keys get 403 from the Lens API. Worker credentials work only on the `/lens/worker/` routes, and those routes never accept a virtual key or the master key. Upgrade workers together with the proxy so their protocol versions match.

## API access

The examples read the proxy address from `LITELLM_URL` and an administrator credential from `LITELLM_API_KEY`. Keep the credential private. These routes have no `/v1` or provider aliases.

Create a lens. This one sets every field and repeats daily:

```bash
curl "$LITELLM_URL/lens" -H "Authorization: Bearer $LITELLM_API_KEY" \
  -H 'Content-Type: application/json' -d '{
    "name": "Research quality", "model": "your-model-alias",
    "context": "Answer the question with cited, retrieved evidence.",
    "source": "traces", "lookback_hours": 24,
    "sample_percent": 100, "sample_size": null, "concurrency": 8,
    "enabled": true, "interval_minutes": 1440, "monthly_budget": 50
  }'
```

The answer is the lens. Its `id` is the lens id, and `jobs[0].id` is the id of the first queued scan.

Queue another scan, list the history and read one scan:

```bash
curl "$LITELLM_URL/lens/$LENS_ID/runs" -X POST \
  -H "Authorization: Bearer $LITELLM_API_KEY" -H 'Content-Type: application/json' -d '{}'
curl "$LITELLM_URL/lens/$LENS_ID/runs?offset=0" -H "Authorization: Bearer $LITELLM_API_KEY"
curl "$LITELLM_URL/lens/$LENS_ID/runs/$JOB_ID" -H "Authorization: Bearer $LITELLM_API_KEY"
```

A POST to `/lens/{lens_id}/runs` queues a scan, or returns the lens unchanged while a scan is still queued or running. The new scan's id is `jobs[0].id` again. The body may carry a complete `settings` object as a one-off override and a `lookback_hours`, and the saved lens stays as it was. The run list leaves out samples, findings and assessments, so read a single scan to get them. Page the list with `offset` in steps of 50.

Settings select activity with `team_id`, exact `filters` and `execution_ids`. Execution ids are opaque strings from `POST /lens/preview/sample`, so pass them on as returned. The preview takes `offset` for paging and `as_of` to keep the time window fixed while you page. It needs Lens storage, so it answers 501 in this release.

Give feedback on a finding with `status` set to `open`, `resolved` or `dismissed`:

```bash
curl "$LITELLM_URL/lens/$LENS_ID/findings/$FINDING_ID" -X PATCH \
  -H "Authorization: Bearer $LITELLM_API_KEY" -H 'Content-Type: application/json' \
  -d '{"status": "dismissed", "reason": "Retries after a provider timeout are expected here."}'
```

## Quality evaluation

betterlite ships no Lens evaluator. LiteLLM's evaluator, [`tests/proxy_behavior/lens/evaluate.py` at the pinned commit](https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/tests/proxy_behavior/lens/evaluate.py), is an external tool. It runs LiteLLM's own Python analysis on labeled fixture traces and sends its model calls to `/v1/chat/completions` on the proxy you point it at. So it measures that Python analysis together with your model, not this worker. The expected labels are used only for scoring. Its dev and held-out cases cover missing outcomes, failed tools, recovery, handoffs, unsupported claims, repeated work, long evidence and prompt injection, and its feedback cases check that accepted behavior stays accepted without hiding new problems.

The evaluator makes paid model calls. Run it from a LiteLLM checkout with your own private credential, and read its missed and unexpected labels, final findings and coverage. A passing dataset does not prove that Lens catches every problem in real traces.

## Upgrading from the original Lens API

Lens now lives under `/lens` instead of `/engine`, list answers use `lenses`, and worker claims use `lens_id`. Old workers can't poll the renamed API, so update API clients to the new paths and fields and recreate every worker from an image built from the new release.

Stop the workers and let active scans finish before you upgrade, and upgrade all proxy instances together: an older proxy can't use the renamed tables. The proxy applies its shipped migrations when it starts, and they include [the rename migration](https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm-proxy-extras/litellm_proxy_extras/migrations/20261001100000_rename_lens/migration.sql) under its upstream name and checksum. It renames the three Lens tables and the scan history id column in place, so saved lenses, findings, history, worker credentials and billing keys survive. The worker image has no database tooling, so all schema work happens through the proxy.
