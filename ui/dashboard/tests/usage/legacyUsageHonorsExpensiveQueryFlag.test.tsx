import UsagePage from "@/app/(dashboard)/old-usage/_components/usage";
import { getSpendString } from "@/utils/dataUtils";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, type MockInstance } from "vitest";
import { act, chooseSelectOption, renderWithProviders, screen, waitFor, within } from "../test-utils";
import { freezeBerlinWinter, jsonReply, stubFetch, thawClock, type SeenRequest } from "./usageFetch";

const SETTINGS = "/sso/get/ui_settings";

interface ProxySettings {
  DISABLE_EXPENSIVE_DB_QUERIES: boolean;
  NUM_SPEND_LOGS_ROWS: number;
}

const providerSpend = [{ provider: "openai", spend: 6.75 }];

const legacy: Record<string, unknown> = {
  "/global/spend/logs": [{ date: "2026-01-14", spend: 12.5 }],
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
  "/global/activity": {
    sum_api_requests: 120,
    sum_total_tokens: 4500,
    daily_data: [{ date: "2026-01-14", api_requests: 120, total_tokens: 4500 }],
  },
  "/global/activity/model": [],
  "/models": { data: [] },
};

const answer = (path: string, settings: ProxySettings) => jsonReply(path === SETTINGS ? settings : legacy[path] ?? {});

const sent = (seen: SeenRequest[]) => seen.map((request) => `${request.method} ${request.path}`);

const renderUsage = () =>
  renderWithProviders(
    <UsagePage
      accessToken="sk-usage-session"
      token="tok"
      userRole="Admin"
      userID="u1"
      keys={null}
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

it("legacyUsageHonorsExpensiveQueryFlag: a proxy past its spend log limit gets no expensive query", async () => {
  const seen = stubFetch((path) => answer(path, { DISABLE_EXPENSIVE_DB_QUERIES: true, NUM_SPEND_LOGS_ROWS: 2500000 }));
  renderUsage();

  expect(await screen.findByText("Database Query Limit Reached")).toBeInTheDocument();
  // the page reads the settings twice, once to render and once before the tag spend query, and both reads stop there
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(sent(seen)).toEqual([`GET ${SETTINGS}`, `GET ${SETTINGS}`]);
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

  await user.click(screen.getByRole("tab", { name: "Tag Based Usage" }));
  await chooseSelectOption(user, screen.getByPlaceholderText("Select tags"), "prod");

  expect(screen.queryByText(/Enterprise only Feature/)).not.toBeInTheDocument();
  await waitFor(() =>
    expect(sent(seen)).toContain(`GET /global/spend/tags?start_date=${weekStart}&end_date=${now}&tags=all-tags,prod`),
  );
});
