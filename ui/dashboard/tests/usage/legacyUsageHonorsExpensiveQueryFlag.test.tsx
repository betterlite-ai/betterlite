import UsagePage from "@/app/(dashboard)/old-usage/_components/usage";
import { formatNumberWithCommas, getSpendString } from "@/utils/dataUtils";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, type MockInstance } from "vitest";
import { chooseSelectOption, renderWithProviders, screen, waitFor, within } from "../test-utils";
import { freezeBerlinWinter, jsonReply, stubFetch, thawClock, type SeenRequest } from "./usageFetch";

const SETTINGS = "/sso/get/ui_settings";

interface ProxySettings {
  DISABLE_EXPENSIVE_DB_QUERIES: boolean;
  NUM_SPEND_LOGS_ROWS: number;
}

const providerSpend = [{ provider: "openai", spend: 6.75 }];
const selectedKey = {
  key_alias: "Alice Laptop",
  token: "c80aac323c8eb800d2bfdd7dbfccd1944532683e5cdc526780f4a4304b6882f3",
};
const monthlySpend = [
  { date: "2026-01-14", spend: 12.503 },
  { date: "2026-01-16", spend: 4.258 },
];
const activity = {
  sum_api_requests: 120,
  sum_total_tokens: 4500,
  daily_data: [{ date: "2026-01-14", api_requests: 120, total_tokens: 4500 }],
};
const modelActivity = {
  model: "usage-gpt",
  sum_api_requests: 37,
  sum_total_tokens: 875,
  daily_data: [{ date: "2026-01-14", api_requests: 37, total_tokens: 875 }],
};

const legacy: Record<string, unknown> = {
  "/global/spend/logs": [{ date: "2025-12-29", spend: 90 }, ...monthlySpend],
  "/global/spend/keys": [{ api_key: "sk-abcdefghijk", key_alias: "prod-key", total_spend: 9.5 }],
  "/global/spend/models": [{ model: "gpt-4o-mini", total_spend: 7.25 }],
  "/global/spend/end_users": [{ end_user: "customer-alpha", total_spend: 3.5, total_count: 42 }],
  "/global/spend/teams": {
    daily_spend: [{ date: "2026-01-14", "team-a": 5 }],
    teams: ["team-a"],
    total_spend_per_team: [{ team_id: "team-a", total_spend: 5 }],
  },
  "/global/spend/tags": { spend_per_tag: [{ name: "prod", spend: 4 }] },
  "/global/spend/all_tag_names": { tag_names: ["prod", "staging"] },
  "/global/spend/provider": providerSpend,
  "/global/activity": activity,
  "/global/activity/model": [modelActivity],
  "/models": { data: [] },
};

const answer = (path: string, settings: ProxySettings) => jsonReply(path === SETTINGS ? settings : legacy[path] ?? {});

const sent = (seen: SeenRequest[]) => seen.map((request) => `${request.method} ${request.path}`);

const renderUsage = (role = "Admin") =>
  renderWithProviders(
    <UsagePage
      accessToken="sk-usage-session"
      token="tok"
      userRole={role}
      userID="u1"
      keys={[selectedKey]}
      premiumUser={false}
    />,
  );

let offset: MockInstance;

beforeEach(() => {
  offset = freezeBerlinWinter();
});

afterEach(() => {
  thawClock(offset);
});

it("legacyUsageHonorsExpensiveQueryFlag: internal users never fetch global spend", () => {
  const seen = stubFetch(() => jsonReply({}));
  renderUsage("Internal User");

  expect(screen.getByText(/Proxy-wide usage is only available to admin users/)).toBeInTheDocument();
  expect(seen).toEqual([]);
});

it("legacyUsageHonorsExpensiveQueryFlag: a proxy past its spend log limit gets no expensive query", async () => {
  const seen = stubFetch((path) => answer(path, { DISABLE_EXPENSIVE_DB_QUERIES: true, NUM_SPEND_LOGS_ROWS: 2500000 }));
  renderUsage();

  expect(await screen.findByText("Database Query Limit Reached")).toBeInTheDocument();
  // ViewUserSpend can load its model selector while the page and tag panel await their settings.
  expect(sent(seen).filter((request) => !request.startsWith("GET /models?"))).toEqual([
    `GET ${SETTINGS}`,
    `GET ${SETTINGS}`,
  ]);
});

it("legacyUsageHonorsExpensiveQueryFlag: an open proxy loads every legacy panel and filters tags without a premium claim", async () => {
  const user = userEvent.setup();
  const seen = stubFetch((path) => answer(path, { DISABLE_EXPENSIVE_DB_QUERIES: false, NUM_SPEND_LOGS_ROWS: 10 }));
  const weekStart = new Date(Date.now() - 7 * 24 * 60 * 60 * 1000).toISOString();
  const now = new Date().toISOString();
  const month = "start_date=2026-01-01&end_date=2026-01-31";
  renderUsage();

  const row = await screen.findByRole("row", { name: /openai/ });
  expect(within(row).getByText(getSpendString(providerSpend[0].spend, 2))).toBeInTheDocument();
  const total = Number(monthlySpend.reduce((sum, day) => sum + day.spend, 0).toFixed(2));
  expect(await screen.findByText(`$${formatNumberWithCommas(total, 4)}`)).toBeInTheDocument();
  await waitFor(() =>
    expect(sent(seen)).toEqual(
      expect.arrayContaining([
        "GET /global/spend/logs",
        "GET /global/spend/keys?limit=5",
        "GET /global/spend/models?limit=5",
        "GET /global/spend/teams",
        "GET /global/spend/all_tag_names",
        "POST /global/spend/end_users",
        `GET /global/spend/provider?${month}`,
        `GET /global/activity?${month}`,
        `GET /global/activity/model?${month}`,
        `GET /global/spend/tags?start_date=${weekStart}&end_date=${now}`,
        `GET /global/spend/tags?start_date=${weekStart}&end_date=${now}&tags=all-tags`,
      ]),
    ),
  );
  expect(seen.find((request) => request.path === "/global/spend/end_users")?.body).toEqual({});

  await user.click(screen.getByRole("tab", { name: "Activity" }));
  expect(await screen.findByText(modelActivity.model)).toBeVisible();
  for (const record of [activity, modelActivity]) {
    const tokens = record.sum_total_tokens.toLocaleString("en-US", { notation: "compact", maximumFractionDigits: 0 });
    expect(screen.getByText(`API Requests ${record.sum_api_requests}`)).toBeVisible();
    expect(screen.getByText(`Tokens ${tokens}`)).toBeVisible();
  }

  await user.click(screen.getByRole("tab", { name: "Tag Based Usage" }));
  await chooseSelectOption(user, screen.getByPlaceholderText("Select tags"), "prod");

  expect(screen.queryByText(/Enterprise only Feature/)).not.toBeInTheDocument();
  await waitFor(() =>
    expect(sent(seen)).toContain(`GET /global/spend/tags?start_date=${weekStart}&end_date=${now}&tags=all-tags,prod`),
  );
});

it("legacyUsageHonorsExpensiveQueryFlag: a viewer selects a key after the initial unfiltered customer read", async () => {
  const user = userEvent.setup();
  const filtered = { end_user: "customer-beta", total_spend: 1.75, total_count: 2 };
  const seen = stubFetch((path, { body }) => {
    if (path === "/global/spend/end_users" && body && typeof body === "object" && "api_key" in body) {
      return jsonReply([filtered]);
    }
    return answer(path, { DISABLE_EXPENSIVE_DB_QUERIES: false, NUM_SPEND_LOGS_ROWS: 10 });
  });
  renderUsage("Admin Viewer");
  await user.click(screen.getByRole("tab", { name: "Customer Usage" }));
  expect(await screen.findByText("customer-alpha")).toBeInTheDocument();
  await chooseSelectOption(user, screen.getByText("All Keys"), selectedKey.key_alias);

  const row = await screen.findByRole("row", { name: /customer-beta/ });
  expect(within(row).getByText(getSpendString(filtered.total_spend, 2))).toBeInTheDocument();
  expect(within(row).getByText(String(filtered.total_count))).toBeInTheDocument();
  expect(screen.queryByText("customer-alpha")).not.toBeInTheDocument();
  expect(seen.filter((request) => request.path === "/global/spend/end_users").map((request) => request.body)).toEqual([
    {},
    {
      api_key: selectedKey.token,
      startTime: new Date(2026, 0, 9, 12).toISOString(),
      endTime: new Date().toISOString(),
    },
  ]);
});
