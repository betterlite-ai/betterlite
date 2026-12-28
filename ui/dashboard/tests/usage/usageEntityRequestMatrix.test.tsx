import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import { getProviderSpend } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityUsageAggregations";
import SpendByProvider from "@/app/(dashboard)/usage/_components/components/EntityUsage/SpendByProvider";
import {
  EMPTY_DAILY_ACTIVITY_METADATA,
  EMPTY_DAILY_ACTIVITY_RESPONSE,
  toDailyData,
  toKeyMetadata,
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

const key = {
  metrics: {
    ...metrics(1.25, 3),
    cache_read_input_tokens: 14,
    cache_creation_input_tokens: 6,
    compression_saved_tokens: 8,
    compression_savings_spend: 0.125,
    prompt_caching_savings_spend: 0.25,
    gateway_injected_caching_savings_spend: 0.0625,
    autorouter_savings_spend: 0.5,
    total_response_time_ms: 450,
    timed_requests: 3,
  },
  metadata: {
    key_alias: "Alice Laptop",
    team_id: null,
    user_id: "alice",
    user_email: "alice@example.org",
    key_exists: true,
  },
};

const keyed = { metrics: key.metrics, metadata: {}, api_key_breakdown: { [KEY_HASH]: key } };
const breakdown = {
  models: { "gpt-4o-mini": keyed },
  model_groups: { "usage-gpt": keyed },
  mcp_servers: { weather: keyed },
  providers: { openai: keyed },
  api_keys: { [KEY_HASH]: key },
  entities: { prod: keyed },
  endpoints: { "/v1/chat/completions": keyed },
};

const aggregated = {
  results: [
    { date: "2026-01-14", metrics: key.metrics, breakdown },
    {
      date: "2026-01-16",
      metrics: metrics(3, 5),
      breakdown: { providers: { openai: provider(2.5, 4), anthropic: provider(0.5, 1) } },
    },
  ],
  metadata: {
    ...EMPTY_DAILY_ACTIVITY_METADATA,
    total_spend: 4.25,
    total_tokens: 120,
    total_prompt_tokens: 80,
    total_completion_tokens: 40,
    total_api_requests: 8,
    total_successful_requests: 8,
    total_cache_read_input_tokens: 14,
    total_cache_creation_input_tokens: 6,
    total_compression_saved_tokens: 8,
    total_compression_savings_spend: 0.125,
    total_prompt_caching_savings_spend: 0.25,
    total_gateway_injected_caching_savings_spend: 0.0625,
    total_autorouter_savings_spend: 0.5,
    total_response_time_ms: 450,
    total_timed_requests: 3,
  },
};

const request = (entityIds: string[]) => ({
  accessToken: "sk-usage-session",
  startTime: new Date(2026, 0, 14, 12),
  endTime: new Date(2026, 0, 16, 12),
  entityIds,
});

interface EntityRow {
  entity: DailyActivityEntity;
  ids: string[];
  apiKey: string;
  search: [input: string, encoded: string];
  excludeEntityIds?: string[];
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
    apiKey: KEY_HASH,
    search: ["Alice Lap", "Alice+Lap"],
    query: "user_id=alice",
    byModelGroup: true,
    exportType: "daily_with_keys",
    format: "json",
  },
  {
    entity: "team",
    ids: ["team-north", "team-south"],
    apiKey: "dd91c1e3de06d75ce17f43c40fc12e89aaa7afd704cbc32026fa49640f0d4af6",
    search: ["Tara North", "Tara+North"],
    query: "team_ids=team-north%2Cteam-south&exclude_team_ids=litellm-dashboard",
    byModelGroup: false,
    exportType: "daily_with_users",
    format: "json",
  },
  {
    entity: "tag",
    ids: ["prod", "batch jobs"],
    apiKey: "b6d27d3fb632e9ef535c6ed91ee1456bef0c055c441163184ef6ede7ab86f17b",
    search: ["north+", "north%2B"],
    query: "tags=prod%2Cbatch+jobs",
    byModelGroup: true,
    exportType: "daily_with_keys",
    format: "json",
  },
  {
    entity: "organization",
    ids: ["org-north", "org-south"],
    apiKey: "76649257d2afb1049adc86a5922d1c355bec9761efa52be0f24ae95f271c62d1",
    search: ["Olga North", "Olga+North"],
    excludeEntityIds: ["org-south"],
    query: "organization_ids=org-north%2Corg-south&exclude_organization_ids=org-south",
    byModelGroup: false,
    exportType: "daily",
    format: "csv",
  },
  {
    entity: "customer",
    ids: ["cust-a", "cust-b"],
    apiKey: KEY_HASH,
    search: ["Alice Lap", "Alice+Lap"],
    excludeEntityIds: ["cust-b"],
    query: "end_user_ids=cust-a%2Ccust-b&exclude_end_user_ids=cust-b",
    byModelGroup: true,
    exportType: "daily_with_users",
    format: "json",
  },
  {
    entity: "agent",
    ids: ["agent-a", "agent-b"],
    apiKey: KEY_HASH,
    search: ["Alice Lap", "Alice+Lap"],
    excludeEntityIds: ["agent-b"],
    query: "agent_ids=agent-a%2Cagent-b&exclude_agent_ids=agent-b",
    byModelGroup: false,
    exportType: "daily_with_models",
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
  const seen = stubFetch(() => jsonReply({}));
  const api = ENTITY_API[row.entity];
  const selected = {
    ...request(row.ids),
    model: "gpt-4o-mini",
    apiKey: row.apiKey,
    ...(row.excludeEntityIds && { excludeEntityIds: row.excludeEntityIds }),
  };
  const topModel = row.byModelGroup ? "usage-gpt" : "gpt-4o-mini";

  await api.aggregated(selected);
  await api.keyPage(selected, 0, 50);
  await api.searchKeys(selected, row.search[0]);
  await api.modelTopKeys(selected, topModel, row.byModelGroup);
  await api.exportRows(selected, row.exportType, row.format);
  await api.aggregated({ ...selected, apiKeyLimit: 1 });

  const base = `/${row.entity}/daily/activity`;
  const query = `${WINDOW}&model=gpt-4o-mini&api_key=${row.apiKey}&${row.query}&timezone=-60`;
  expect(seen.map((sent) => sent.path)).toEqual([
    `${base}/aggregated?${query}`,
    `${base}/aggregated/keys?${query}&offset=0&limit=50`,
    `${base}/aggregated/search?${query}&search=${row.search[1]}`,
    `${base}/aggregated/model_top_keys?${query}&model_group=${topModel}&by_model_group=${row.byModelGroup}`,
    `${base}/export?${query}&export_type=${row.exportType}&format=${row.format}`,
    `${base}/aggregated?${query}&api_key_limit=1`,
  ]);
  expect(seen.every((sent) => sent.method === "GET" && sent.authorization === "Bearer sk-usage-session")).toBe(true);
});

it("usageEntityRequestMatrix: empty selections omit filters and optional limits only travel with their request", async () => {
  const seen = stubFetch(() => jsonReply({}));
  const selected = { ...request([]), excludeEntityIds: [], apiKey: null, model: null };
  await ENTITY_API.user.aggregated(selected);
  await ENTITY_API.user.searchKeys(selected, "north+", 10);
  await ENTITY_API.user.modelTopKeys(selected, "usage-gpt", true, 5);
  await ENTITY_API.organization.aggregated(selected);

  const base = "/user/daily/activity/aggregated";
  expect(seen.map((sent) => sent.path)).toEqual([
    `${base}?${WINDOW}&timezone=-60`,
    `${base}/search?${WINDOW}&timezone=-60&search=north%2B&limit=10`,
    `${base}/model_top_keys?${WINDOW}&timezone=-60&model_group=usage-gpt&by_model_group=true&limit=5`,
    `/organization/daily/activity/aggregated?${WINDOW}&timezone=-60`,
  ]);
});

// the pages only ever exclude the dashboard team, but the adapter names every entity's exclusion parameter
const exclusions = [
  ["organization", "org-b", "exclude_organization_ids"],
  ["customer", "cust-b", "exclude_end_user_ids"],
  ["agent", "agent-b", "exclude_agent_ids"],
] as const;

it.each(exclusions)("usageEntityRequestMatrix: %s exclusions keep their own name", async (entity, id, name) => {
  const seen = stubFetch(() => jsonReply({}));

  await ENTITY_API[entity].aggregated({ ...request([]), excludeEntityIds: [id] });

  expect(seen.map((sent) => sent.path)).toEqual([
    `/${entity}/daily/activity/aggregated?${WINDOW}&${name}=${id}&timezone=-60`,
  ]);
});

it("usageEntityRequestMatrix: the provider table shows the spend of the fetched record", async () => {
  stubFetch(() => jsonReply(aggregated));
  const fetched = await ENTITY_API.tag.aggregated(request(["prod"]));
  const openaiSpend = (fetched.results ?? []).reduce(
    (sum, day) => sum + (day.breakdown?.providers?.openai?.metrics.spend ?? 0),
    0,
  );

  const days = toDailyData(fetched);
  expect(days[0]).toEqual(aggregated.results[0]);
  expect(days[1].breakdown).toEqual({
    models: {},
    model_groups: {},
    api_keys: {},
    entities: {},
    mcp_servers: {},
    endpoints: {},
    providers: aggregated.results[1].breakdown.providers,
  });
  expect(fetched.metadata).toEqual(aggregated.metadata);
  render(<SpendByProvider loading={false} isDateChanging={false} providerSpend={getProviderSpend(days)} />);

  const row = screen.getByRole("row", { name: /openai/ });
  expect(within(row).getByText(getSpendString(openaiSpend, 2))).toBeInTheDocument();
  expect(screen.getByRole("row", { name: /anthropic/ })).toBeInTheDocument();
});

it("usageEntityRequestMatrix: empty and deleted key metadata preserve their distinct states", () => {
  expect(EMPTY_DAILY_ACTIVITY_RESPONSE).toEqual({
    results: [],
    metadata: {
      has_more: false,
      page: 1,
      total_pages: 1,
      total_spend: 0,
      total_flat_cost: 0,
      total_api_requests: 0,
      total_successful_requests: 0,
      total_failed_requests: 0,
      total_tokens: 0,
      total_prompt_tokens: 0,
      total_completion_tokens: 0,
      total_cache_read_input_tokens: 0,
      total_cache_creation_input_tokens: 0,
      total_compression_saved_tokens: 0,
      total_compression_savings_spend: 0,
      total_prompt_caching_savings_spend: 0,
      total_gateway_injected_caching_savings_spend: 0,
      total_autorouter_savings_spend: 0,
      total_response_time_ms: 0,
      total_timed_requests: 0,
    },
  });
  expect(toDailyData(EMPTY_DAILY_ACTIVITY_RESPONSE)).toEqual([]);
  expect(toKeyMetadata(undefined)).toEqual({ key_alias: null, team_id: null });
  expect(toKeyMetadata({ key_exists: false, key_alias: "retired" })).toEqual({
    key_alias: "retired",
    team_id: null,
    key_exists: false,
  });
});
