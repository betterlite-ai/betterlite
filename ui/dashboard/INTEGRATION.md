# Dashboard integration

The dashboard is LiteLLM's exported Next.js application served from the `ui` folder beside the betterlite binary. It talks to the proxy only through the public routes LiteLLM already has, so nothing here adds a route, a Next server or a second UI in Rust. This file lists the requests the shell makes, in order, and the settings that change them.

## Startup

1. The browser loads `/ui/` or a page under it. The export's asset prefix `/litellm-asset-prefix` and its discovery path `/litellm/.well-known/litellm-ui-config` are rewritten at serve time: with `SERVER_ROOT_PATH=/gateway` the shell asks for `/gateway/.well-known/litellm-ui-config`, and without a root it keeps the `/litellm/...` alias. Both aliases answer the same body.
2. `AuthProvider` awaits `getUiConfig` before anything else. The answer's `server_root_path` and `proxy_base_url` set the networking singleton, and only then does `authLoading` clear. A production build has no `NEXT_PUBLIC_BASE_URL`, so the API base is the page's origin plus the scalar root, appended once. `PROXY_BASE_URL` reaches the browser through discovery and is never compiled into the bundle. A stored, validated http(s) `litellm_worker_url` wins for worker calls.
3. Once discovery has set the base, `30-browser-paths.patch` points the page's icon link at `{base}/get_favicon`. The exported head cannot know the root, so until then the build-prefixed bundled icon stays.
4. The login shell reads `/get/ui_theme_settings`, `/get_image` and `/get_favicon`. A logo or favicon set as an http(s) URL answers 307 to that URL. With no logo configured, `/get_image` answers 404 and the sidebar shows the betterlite wordmark as text.

Development builds keep the retained default of `http://localhost:4000` unless `NEXT_PUBLIC_USE_REWRITES=true`. The static proxy does not implement Next rewrites, so that mode only works under `next dev`.

## Sign-in and the session

Normal sign-in POSTs JSON `username` and `password` to `{base}/v2/login` with `credentials: "include"`. The proxy sets the `token` cookie and answers `redirect_url` and `token`, and the shell follows `redirect_url`. A successful login needs the database even when `UI_USERNAME` and `UI_PASSWORD` match, since the session key is a database row. Worker sign-in uses `/v3/login` and `/v3/login/exchange` and keeps only the exchanged token.

The cookie holds a signed JWT. The client checks its expiry, then sends its `key` claim, never the whole JWT, as `Bearer <key>` under the claim's `auth_header_name`. That name is `Authorization` unless `general_settings.litellm_key_header_name` sets another header. Return URLs stay same-origin, and `password_reset_required` still sends the user to the reset page.

An already signed-in visitor on the login page, and a finished code exchange, go to `uiHref("")`, which carries the root. Upstream hardcoded `/ui` there, so a prefixed deployment landed on the origin root.

Once signed in, the shared hooks request `/sso/get/ui_settings`, `/get/ui_settings`, `/health/readiness/details`, `/api/plugins`, `/get/user_banner`, `/get/latest_release_info` and `/team/list` for the sidebar's role decisions. The organization hook calls `/organization/list` only when its `premiumUser` guard allows it. B145 replaces that guard when it adapts the organization pages. The default key page also starts `/v2/team/list` and `/key/list`, which belong to B145.

Sign-out POSTs `/session/logout` with the session key first. Then it clears the token cookies on every path, the return URL and the `litellm_selected_worker_id` and `litellm_worker_url` local storage keys, and follows `PROXY_LOGOUT_URL` or the retained empty-string fallback. The proxy deletes the key row, so the old key answers 401 afterwards.

## Settings

All keys keep their LiteLLM names and their owners' defaults.

| Setting | Default | Effect |
| --- | --- | --- |
| `UI_USERNAME` | `admin` | admin login name |
| `UI_PASSWORD` | the master key | admin password |
| `general_settings.master_key` or `LITELLM_MASTER_KEY` | must be set | signs the session JWT |
| `general_settings.disable_env_credential_login` | false | refuses the environment credentials |
| `general_settings.disable_password_login_when_sso_enabled` | false | hides password login once SSO is set up |
| `DISABLE_ADMIN_UI` | false | discovery reports the UI disabled and the shell shows "Admin UI Disabled" |
| `AUTO_REDIRECT_UI_LOGIN_TO_SSO`, `general_settings.auto_redirect_ui_login_to_sso` | false | ORed, and only with SSO configured |
| `LITELLM_HIDE_DEFAULT_CREDENTIALS_HINT`, `general_settings.hide_default_credentials_hint` | false | hides the default credentials hint |
| `SERVER_ROOT_PATH`, `SERVER_ROOT_PATHS` | empty | scalar root and extra roots |
| `PROXY_BASE_URL` | absent | public base reported by discovery |
| `litellm_settings.ui_theme_config` logo, dark logo and favicon | null | theme values, then the environment below |
| `UI_LOGO_PATH`, `UI_LOGO_PATH_DARK`, `LITELLM_FAVICON_URL` | absent | public http(s) fallbacks; local paths stay server-side |
| `PROXY_LOGOUT_URL`, `LITELLM_UI_API_DOC_BASE_URL` | absent | logout target and the base shown in API examples |
| `general_settings.default_team_disabled`, `PROXY_DEFAULT_TEAM_DISABLED` | false | reported as `DEFAULT_TEAM_DISABLED` |

`LITELLM_UI_SESSION_DURATION` (24h) and `litellm_settings.max_ui_session_budget` (1.0) belong to the login routes. `LITELLM_UI_PATH`, `LITELLM_ASSETS_PATH` and `LITELLM_NON_ROOT` keep the static serving defaults in BUILD.md. SSO access control stays `general_settings.ui_access_mode` and is never a subscription gate.

## Checks

`bash tools/dashboard/build.sh check ui/dashboard/tests/session` runs the retained `AuthProvider`, `getUiConfig`, `loginCall`, `useAuthorized` and `useLogout` against a stubbed fetch, plus the upstream `cookieUtils`, `returnUrlUtils` and `resolveApiBase` tests listed in `upstream-tests.json`.

`bash tools/dashboard/browser-check.sh [--test <binary>]` builds betterlite and the bundle, installs the bundle beside a copy of the binary in `target/dashboard/layout`, installs the separately locked Playwright package in `tools/dashboard/browser` and its Chromium into `PLAYWRIGHT_BROWSERS_PATH` (default `target/dashboard/browsers`), runs strict `tsc`, ESLint and Prettier over that package, then runs `cargo nextest run -p betterlite-dashboard-browser --ignore-default-filter --no-tests=fail`. An unknown `--test` name fails. Without `POSTGRES_TEST_URL`, nextest's setup script starts a PostgreSQL container.

`dashboard_browser_boots` starts the real binary three times on one seeded database: at the root, at `/gateway` with a custom key header and logo and favicon URLs, and with the UI disabled. Each run drives headless Chromium through `tools/dashboard/browser/bootstrap`. It checks discovery before login, failed and successful sign-in, a reload with the real cookie, the API reference page, a client-side move to the keys page over RSC requests, logout, the redirects and the wordmark. Every page also fails on a missing first-party script, style, font or flight payload, on a hydration error and on a cross-origin management request.

Page tests reuse `tools/dashboard-browser/tests/support/mod.rs` through `#[path = "support/mod.rs"] mod support;`. `Dashboard::provision` takes a `FixtureSeed`, `start` takes the config, the root and extra environment and returns the origin, and `browse` runs spec files from `tools/dashboard/browser` against it. The gateway and Playwright each lead their own process group under `setpriv --pdeathsig KILL`, so they die with the test, and the database is dropped when `Dashboard` goes out of scope. A missing binary, bundle, browser or Postgres server fails the test.

The HTTP contract of the same routes is in `tools/oracle/cases/ui/bootstrap`, which needs no built bundle.
