import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import { getProviderSpend } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityUsageAggregations";
import SpendByProvider from "@/app/(dashboard)/usage/_components/components/EntityUsage/SpendByProvider";
import {
  toDailyData,
  type DailyActivityEntity,
  type ExportFormat,
  type ExportType,
} from "@/components/UsagePage/dailyActivityApi";
import { getSpendString } from "@/utils/dataUtils";
import { render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, type MockInstance } from "vitest";
import { freezeBerlinWinter, jsonReply, stubFetch, thawClock } from "./usageFetch";

// sha256 of the seeded sk-alice-laptop token, the hash the key detail panel sends back as api_key
const KEY_HASH = "c80aac323c8eb800d2bfdd7dbfccd1944532683e5cdc526780f4a4304b6882f3";
const WINDOW = "start_date=2026-01-14&end_date=2026-01-16";

const metrics = (spend: number, requests: number) => ({
  spend,
  flat_cost: 0,
  prompt_tokens: requests * 10,
  completion_tokens: requests * 5,
  total_tokens: requests * 15,
  cache_read_input_tokens: 0,
  cache_creation_input_tokens: 0,
  compression_saved_tokens: 0,
  compression_savings_spend: 0,
  prompt_caching_savings_spend: 0,
  gateway_injected_caching_savings_spend: 0,
  autorouter_savings_spend: 0,
  api_requests: requests,
  successful_requests: requests,
  failed_requests: 0,
  total_response_time_ms: 0,
  timed_requests: 0,
});

const provider = (spend: number, requests: number) => ({
  metrics: metrics(spend, requests),
  metadata: {},
  api_key_breakdown: {},
});

const aggregated = {
  results: [
    { date: "2026-01-14", metrics: metrics(1.25, 3), breakdown: { providers: { openai: provider(1.25, 3) } } },
    {
      date: "2026-01-16",
      metrics: metrics(3, 5),
      breakdown: { providers: { openai: provider(2.5, 4), anthropic: provider(0.5, 1) } },
    },
  ],
  metadata: { total_spend: 4.25, total_api_requests: 8, page: 1, total_pages: 1, has_more: false },
};

const keyPage = { api_keys: [], total_api_keys: 0, offset: 0, limit: 50 };

const answer = (path: string) => (path.endsWith("/aggregated") ? jsonReply(aggregated) : jsonReply(keyPage));

const request = (entityIds: string[]) => ({
  accessToken: "sk-usage-session",
  startTime: new Date(2026, 0, 14, 12),
  endTime: new Date(2026, 0, 16, 12),
  entityIds,
});

interface EntityRow {
  entity: DailyActivityEntity;
  ids: string[];
  query: string;
  byModelGroup: boolean;
  exportType: ExportType;
  format: ExportFormat;
}

// user sends only the first selection, team always excludes the dashboard's session team, the rest join with commas
const matrix: EntityRow[] = [
  {
    entity: "user",
    ids: ["alice", "bob"],
    query: "user_id=alice",
    byModelGroup: true,
    exportType: "daily",
    format: "csv",
  },
  {
    entity: "team",
    ids: ["team-north", "team-south"],
    query: "team_ids=team-north%2Cteam-south&exclude_team_ids=litellm-dashboard",
    byModelGroup: false,
    exportType: "daily_with_users",
    format: "json",
  },
  {
    entity: "tag",
    ids: ["prod", "batch jobs"],
    query: "tags=prod%2Cbatch+jobs",
    byModelGroup: true,
    exportType: "daily_with_models",
    format: "csv",
  },
  {
    entity: "organization",
    ids: ["org-a", "org-b"],
    query: "organization_ids=org-a%2Corg-b",
    byModelGroup: false,
    exportType: "daily_with_keys",
    format: "json",
  },
  {
    entity: "customer",
    ids: ["cust-a", "cust-b"],
    query: "end_user_ids=cust-a%2Ccust-b",
    byModelGroup: true,
    exportType: "daily_with_users",
    format: "json",
  },
  {
    entity: "agent",
    ids: ["agent-a", "agent-b"],
    query: "agent_ids=agent-a%2Cagent-b",
    byModelGroup: false,
    exportType: "daily_with_users",
    format: "csv",
  },
];

let offset: MockInstance;

beforeEach(() => {
  offset = freezeBerlinWinter();
});

afterEach(() => {
  thawClock(offset);
});

it.each(matrix)("usageEntityRequestMatrix: $entity sends its filters, timezone and continuations", async (row) => {
  const seen = stubFetch(answer);
  const api = ENTITY_API[row.entity];
  const selected = request(row.ids);

  await api.aggregated(selected);
  await api.keyPage(selected, 0, 50);
  await api.searchKeys(selected, "Alice Lap+");
  await api.modelTopKeys(selected, "usage-gpt", row.byModelGroup);
  await api.exportRows(selected, row.exportType, row.format);
  await api.aggregated({ ...selected, apiKey: KEY_HASH, apiKeyLimit: 1 });

  const base = `/${row.entity}/daily/activity`;
  expect(seen.map((sent) => sent.path)).toEqual([
    `${base}/aggregated?${WINDOW}&${row.query}&timezone=-60`,
    `${base}/aggregated/keys?${WINDOW}&${row.query}&timezone=-60&offset=0&limit=50`,
    `${base}/aggregated/search?${WINDOW}&${row.query}&timezone=-60&search=Alice+Lap%2B`,
    `${base}/aggregated/model_top_keys?${WINDOW}&${row.query}&timezone=-60&model_group=usage-gpt&by_model_group=${row.byModelGroup}`,
    `${base}/export?${WINDOW}&${row.query}&timezone=-60&export_type=${row.exportType}&format=${row.format}`,
    `${base}/aggregated?${WINDOW}&api_key=${KEY_HASH}&${row.query}&timezone=-60&api_key_limit=1`,
  ]);
  expect(seen.every((sent) => sent.method === "GET" && !sent.path.includes("include_current_utc_day"))).toBe(true);
});

// the pages only ever exclude the dashboard team, but the adapter names every entity's exclusion parameter
const exclusions = [
  ["organization", "org-b", "exclude_organization_ids"],
  ["customer", "cust-b", "exclude_end_user_ids"],
  ["agent", "agent-b", "exclude_agent_ids"],
] as const;

it.each(exclusions)("usageEntityRequestMatrix: %s exclusions keep their own name", async (entity, id, name) => {
  const seen = stubFetch(answer);

  await ENTITY_API[entity].aggregated({ ...request([]), excludeEntityIds: [id] });

  expect(seen.map((sent) => sent.path)).toEqual([
    `/${entity}/daily/activity/aggregated?${WINDOW}&${name}=${id}&timezone=-60`,
  ]);
});

it("usageEntityRequestMatrix: the provider table shows the spend of the fetched record", async () => {
  stubFetch(answer);
  const fetched = await ENTITY_API.tag.aggregated(request(["prod"]));
  const openaiSpend = (fetched.results ?? []).reduce(
    (sum, day) => sum + (day.breakdown?.providers?.openai?.metrics.spend ?? 0),
    0,
  );

  render(
    <SpendByProvider loading={false} isDateChanging={false} providerSpend={getProviderSpend(toDailyData(fetched))} />,
  );

  const row = screen.getByRole("row", { name: /openai/ });
  expect(within(row).getByText(getSpendString(openaiSpend, 2))).toBeInTheDocument();
  expect(screen.getByRole("row", { name: /anthropic/ })).toBeInTheDocument();
});
