import { useUserEmailLookup, useUserLookup } from "@/app/(dashboard)/hooks/users/useUsers";
import { setGlobalLitellmHeaderName, switchToWorkerUrl } from "@/components/networking";
import SpendLogsTable from "@/components/view_logs";
import type { LogEntry } from "@/components/view_logs/columns";
import RequestLogsPanel from "@/components/view_logs/RequestLogsPanel";
import { RequestLogsFilters } from "@/components/view_logs/RequestLogsFilters";
import AgentTracesPage from "@/components/view_logs/TraceView/AgentTracesPage";
import { QueryClientProvider } from "@tanstack/react-query";
import userEvent from "@testing-library/user-event";
import type { PropsWithChildren } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { fireEvent, renderHook, renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";

const session = vi.hoisted(() => ({
  accessToken: "sk-session",
  userRole: "Admin",
  userId: "u-one",
  premiumUser: false,
}));
vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({ default: () => session }));
vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({ useOrganizations: () => ({ data: [] }) }));

const BASE = "http://proxy.test:4000/gateway";
const AUTH = "Bearer sk-session";
const DAY_MS = 86_400_000;
const CURSOR = "2026-07-23 01:05:00|hash-one|sess-one";
const NOT_ENABLED = "Agent tracing is not enabled. Set `tracing:` in general_settings and CLICKHOUSE_URL.";
const SORTED = "sort_by=startTime&sort_order=desc";
const SLOW = { timeout: 5000 };
const panelProps = { accessToken: "sk-session", token: "jwt-session", userRole: "Admin", userID: "u-one" };

const logRow = (requestId: string, extra: Partial<LogEntry> = {}): LogEntry => ({
  request_id: requestId,
  api_key: "hash-one",
  team_id: "team-logs",
  model: "alpha-chat",
  model_id: "id-alpha",
  call_type: "acompletion",
  spend: 0.001,
  total_tokens: 12,
  prompt_tokens: 7,
  completion_tokens: 5,
  startTime: "2026-07-23T01:00:00Z",
  endTime: "2026-07-23T01:00:01Z",
  cache_hit: "False",
  user: "u-one",
  messages: [],
  response: {},
  ...extra,
});
const firstPage = Array.from({ length: 25 }, (_unused, index) => logRow(`one-f${String(index + 1).padStart(2, "0")}`));
const inSession = { session_id: "sess-one", session_total_count: 2 };
const oneB = logRow("one-b", {
  ...inSession,
  litellm_call_id: "call-one-b",
  startTime: "2026-07-23T01:05:00Z",
  endTime: "2026-07-23T01:05:02Z",
});
const question = { role: "user", content: "What did the payload say?" };
const payload = {
  request_id: "one-b",
  messages: [question],
  response: { choices: [{ message: { role: "assistant", content: "The payload came from the detail call." } }] },
  proxy_server_request: { model: "alpha-chat", messages: [question] },
};
const models = [
  { model_name: "alpha-chat", litellm_params: { model: "openai/alpha" }, model_info: { id: "id-alpha" } },
  { model_name: "beta-chat", litellm_params: { model: "openai/beta" }, model_info: { id: "id-beta" } },
];
const people = [
  { user_id: "u-alpha", user_email: "alpha@example.com" },
  { user_id: "u-beta", user_email: "beta@example.com" },
  { user_id: "u-gamma", user_email: null },
  { user_id: "u-one", user_email: "one@example.com" },
];
const facetPage = { data: [], meta: { page: 1, page_size: 50, has_more: false }, links: { self: "", next: null } };
const fixedReplies: Record<string, unknown> = {
  "/spend/logs/ui/one-b": payload,
  "/spend/logs/session/ui": {
    data: [logRow("one-a", inSession), oneB],
    total: 2,
    page: 1,
    page_size: 100,
    total_pages: 1,
  },
  "/v2/model/info": { data: models, total_count: 2, current_page: 1, total_pages: 1, size: 50 },
  "/team/list": [],
  "/v2/team/list": { teams: [], total: 0 },
  "/key/list": { keys: [], total_count: 0, current_page: 1, total_pages: 0 },
  "/management/v1/spend_logs/users": facetPage,
  "/management/v1/spend_logs/end_users": facetPage,
};

const spendLogsPage = (params: URLSearchParams) => {
  if (params.has("request_id")) return { data: [oneB], total: 1, page: 1, page_size: 1, total_pages: 1 };
  const last = { next_session_cursor: null, has_more: false };
  if (params.has("exclude_internal_health_checks"))
    return { data: firstPage.slice(0, 2), total: 2, page: 1, page_size: 25, total_pages: 1, ...last };
  if (params.has("session_cursor"))
    return { data: [logRow("one-a")], total: 26, page: 2, page_size: 25, total_pages: 2, ...last };
  return {
    data: firstPage,
    total: 26,
    page: 1,
    page_size: 25,
    total_pages: 2,
    next_session_cursor: CURSOR,
    has_more: true,
  };
};

const keyAliasPage = (params: URLSearchParams) => {
  if (params.has("search"))
    return { aliases: ["dev & ops"], total_count: 1, current_page: 1, total_pages: 1, size: 50 };
  if (params.get("page") === "2")
    return { aliases: ["late-alias"], total_count: 3, current_page: 2, total_pages: 2, size: 50 };
  return { aliases: ["ops-alias", "dev-alias"], total_count: 3, current_page: 1, total_pages: 2, size: 50 };
};

const userListPage = (params: URLSearchParams) => {
  const ids = (params.get("user_ids") ?? "").split(",");
  const users = people.filter((person) => ids.includes(person.user_id));
  return { users, total: users.length, page: 1, page_size: users.length, total_pages: 1 };
};

const reply = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

const answer = (url: URL): Response => {
  const path = url.pathname.replace(/^\/gateway/, "");
  if (path.startsWith("/v1/traces")) return reply({ detail: NOT_ENABLED }, 501);
  if (path === "/spend/logs/ui") return reply(spendLogsPage(url.searchParams));
  if (path === "/key/aliases") return reply(keyAliasPage(url.searchParams));
  if (path === "/user/list") return reply(userListPage(url.searchParams));
  return reply(fixedReplies[path] ?? {});
};

const calls: { url: string; auth: string | null }[] = [];
const transport = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
  const url = input instanceof Request ? input.url : String(input);
  const headers = input instanceof Request ? input.headers : new Headers(init?.headers);
  calls.push({ url, auth: headers.get("X-Session") });
  return answer(new URL(url, window.location.origin));
};
const urls = () => calls.map((call) => call.url);
const listCalls = () => calls.filter((call) => call.url.startsWith(`${BASE}/spend/logs/ui?`));
const offBase = () => calls.filter((call) => !call.url.startsWith(`${BASE}/`));

interface LogsRange {
  start: string;
  end: string;
}
const rangeOf = (url: string): LogsRange => {
  const params = new URL(url).searchParams;
  return { start: params.get("start_date") ?? "", end: params.get("end_date") ?? "" };
};
const listUrl = (range: LogsRange, rest: string) =>
  `${BASE}/spend/logs/ui?${new URLSearchParams({ start_date: range.start, end_date: range.end })}&${rest}`;
const utcMs = (value: string) => Date.parse(`${value.replace(" ", "T")}Z`);
const expectDayRange = (range: LogsRange) => {
  expect(range.start).toMatch(/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:00$/);
  expect(range.end).toMatch(/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$/);
  expect(utcMs(range.end) - utcMs(range.start)).toBeGreaterThanOrEqual(DAY_MS);
  expect(utcMs(range.end) - utcMs(range.start)).toBeLessThan(DAY_MS + 120_000);
};
const scrollToEnd = (list: HTMLElement) => {
  Object.defineProperty(list, "scrollTop", { value: 90, configurable: true });
  Object.defineProperty(list, "clientHeight", { value: 10, configurable: true });
  Object.defineProperty(list, "scrollHeight", { value: 100, configurable: true });
  fireEvent.scroll(list);
};
const queryWrapper = ({ children }: PropsWithChildren) => (
  <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>
);

beforeEach(() => {
  calls.length = 0;
  testQueryClient.clear();
  sessionStorage.clear();
  sessionStorage.setItem("isLiveTail", "false");
  switchToWorkerUrl(BASE);
  setGlobalLitellmHeaderName("X-Session");
  vi.stubGlobal("fetch", vi.fn(transport));
});
afterEach(() => {
  vi.unstubAllGlobals();
  switchToWorkerUrl(null);
  setGlobalLitellmHeaderName();
});

it("emitsLogPageRequests", async () => {
  const user = userEvent.setup();
  renderWithProviders(<RequestLogsPanel {...panelProps} isActive />);
  expect(await screen.findByText("Showing 1-25 of 26", {}, SLOW)).toBeInTheDocument();
  const [first] = listCalls();
  expectDayRange(rangeOf(first.url));
  expect(first).toEqual({
    url: listUrl(rangeOf(first.url), `page=1&page_size=25&${SORTED}&group_by_session=true`),
    auth: AUTH,
  });

  fireEvent.click(screen.getByTestId("pagination-next"));
  expect(await screen.findByText("Showing 26-26 of 26")).toBeInTheDocument();
  const second = listCalls().at(-1)?.url ?? "";
  const cursor = new URLSearchParams({ session_cursor: CURSOR });
  expect(second).toBe(listUrl(rangeOf(second), `page=2&page_size=25&${SORTED}&group_by_session=true&${cursor}`));
  expect(cursor.toString()).toBe("session_cursor=2026-07-23+01%3A05%3A00%7Chash-one%7Csess-one");

  await user.click(screen.getByRole("switch", { name: "Hide Health Checks" }));
  expect(await screen.findByText("Showing 1-2 of 2")).toBeInTheDocument();
  const third = listCalls().at(-1)?.url ?? "";
  const healthRest = `page=1&page_size=25&${SORTED}&exclude_internal_health_checks=true&group_by_session=true`;
  expect(third).toBe(listUrl(rangeOf(third), healthRest));
  expect(sessionStorage.getItem("excludeInternalHealthChecks")).toBe("true");
  expect(listCalls().filter((call) => call.auth !== AUTH)).toEqual([]);
  expect(offBase()).toEqual([]);
});

it("opensLogPayloadAndSession", async () => {
  renderWithProviders(<RequestLogsPanel {...panelProps} isActive />, { searchParams: "?log_id=one-b" });
  expect(await screen.findAllByText("What did the payload say?", {}, SLOW)).not.toHaveLength(0);
  expect(screen.getAllByText("The payload came from the detail call.")).not.toHaveLength(0);
  const deepLink = calls.find((call) => call.url.includes("request_id=one-b"))?.url ?? "";
  const range = rangeOf(deepLink);
  expectDayRange(range);
  expect(deepLink).toBe(listUrl(range, "page=1&page_size=1&request_id=one-b"));
  expect(urls()).toContain(`${BASE}/spend/logs/ui/one-b?start_date=${encodeURIComponent(range.start)}`);
  expect(urls()).toContain(`${BASE}/spend/logs/session/ui?session_id=sess-one&page=1&page_size=100`);
  expect(calls.filter((call) => call.url.includes("/spend/logs/") && call.auth !== AUTH)).toEqual([]);
  expect(offBase()).toEqual([]);
});

it("logFiltersUseSelectors", async () => {
  const user = userEvent.setup();
  const filters: Record<string, string> = { team_id: "team-logs" };
  const logsWindow = { start_date: "2026-07-22 12:00:00", end_date: "2026-07-23 12:00:00" };
  renderWithProviders(
    <RequestLogsFilters get={(id) => filters[id]} set={vi.fn()} teams={[]} logsWindow={logsWindow} />,
  );
  await waitFor(() => expect(urls()).toContain(`${BASE}/key/aliases?page=1&size=50&team_id=team-logs`));
  await waitFor(() => expect(urls()).toContain(`${BASE}/v2/model/info?include_team_models=true&page=1&size=50`));

  const aliasInput = screen.getByPlaceholderText("Search a key alias");
  await user.click(aliasInput);
  expect(await screen.findByRole("option", { name: "ops-alias" })).toBeInTheDocument();
  scrollToEnd(await screen.findByTestId("paginated-search-select-list"));
  await waitFor(() => expect(urls()).toContain(`${BASE}/key/aliases?page=2&size=50&team_id=team-logs`));
  expect(await screen.findByRole("option", { name: "late-alias" })).toBeInTheDocument();
  fireEvent.change(aliasInput, { target: { value: "& dev/50%" } });
  await waitFor(() =>
    expect(urls()).toContain(`${BASE}/key/aliases?page=1&size=50&search=%26+dev%2F50%25&team_id=team-logs`),
  );
  expect(await screen.findByRole("option", { name: "dev & ops" })).toBeInTheDocument();
  await user.keyboard("{Escape}");

  await user.click(screen.getByPlaceholderText("Search a model"));
  expect(await screen.findByRole("option", { name: /beta-chat/ })).toBeInTheDocument();

  const emails = renderHook(() => useUserEmailLookup(["u-gamma", "u-alpha", "u-beta", "u-alpha", ""]), {
    wrapper: queryWrapper,
  });
  await waitFor(() =>
    expect(emails.result.current.data).toEqual({ "u-alpha": "alpha@example.com", "u-beta": "beta@example.com" }),
  );
  expect(urls()).toContain(`${BASE}/user/list?user_ids=u-alpha%2Cu-beta%2Cu-gamma&page=1&page_size=3`);
  const owner = renderHook(() => useUserLookup("u-beta"), { wrapper: queryWrapper });
  await waitFor(() => expect(owner.result.current.data).toEqual(people[1]));
  expect(urls()).toContain(`${BASE}/user/list?user_ids=u-beta&page=1&page_size=1`);
  expect(calls.filter((call) => call.url.includes("/key/aliases") && call.auth !== AUTH)).toEqual([]);
  expect(offBase()).toEqual([]);
});

it("showsUnavailableAudit", async () => {
  const user = userEvent.setup();
  renderWithProviders(<SpendLogsTable {...panelProps} premiumUser={false} />);
  await user.click(await screen.findByRole("tab", { name: "Audit Logs" }, SLOW));
  const status = await screen.findByText("Audit log history is unavailable in this build.");
  expect(status).toHaveAttribute("role", "status");
  expect(status.parentElement).toHaveTextContent("Audit Logs");
  expect(status.parentElement).not.toHaveTextContent(/enterprise|premium|upgrade/i);
  await waitFor(() => expect(urls().some((url) => url.startsWith(`${BASE}/v2/team/list?`))).toBe(true));
  await waitFor(() => expect(listCalls().length).toBeGreaterThan(0));
  expect(calls.filter((call) => call.url.includes("/audit"))).toEqual([]);
  expect(offBase()).toEqual([]);
});

it("traceUnavailableDoesNotReportSuccess", async () => {
  const user = userEvent.setup();
  renderWithProviders(<AgentTracesPage accessToken="sk-session" />);
  expect(await screen.findByText("Tracing is not enabled", {}, SLOW)).toBeInTheDocument();
  expect(screen.queryByText("Tracing enabled")).not.toBeInTheDocument();
  const [list] = calls;
  const params = new URL(list.url).searchParams;
  const start = params.get("start_ms") ?? "";
  const end = params.get("end_ms") ?? "";
  expect(list).toEqual({ url: `${BASE}/v1/traces?start_ms=${start}&end_ms=${end}`, auth: AUTH });
  expect(Number(end) - Number(start)).toBe(DAY_MS);

  await user.click(screen.getByRole("button", { name: "Check setup" }));
  await waitFor(() => expect(calls).toHaveLength(2));
  expect(await screen.findByText(/Tracing is still unavailable/)).toBeInTheDocument();
  expect(screen.getByText("Tracing is not enabled")).toBeInTheDocument();
  expect(screen.queryByText(/Test trace received|Traces received/)).not.toBeInTheDocument();
  expect(calls.filter((call) => !call.url.startsWith(`${BASE}/v1/traces?start_ms=`))).toEqual([]);
  expect(calls.filter((call) => call.url.endsWith("?start_ms=0"))).toEqual([]);
  expect(calls.filter((call) => call.auth !== AUTH)).toEqual([]);
});
