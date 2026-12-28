import { useMultiCostEstimate } from "@/app/(dashboard)/cost-tracking/_components/pricing_calculator/use_multi_cost_estimate";
import type { ModelEntry } from "@/app/(dashboard)/cost-tracking/_components/pricing_calculator/types";
import { afterEach, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "../test-utils";
import { jsonReply, stubFetch, type SentRequest } from "./costFetch";

interface EstimateBody {
  model: string;
  input_tokens: number;
  output_tokens: number;
  num_requests_per_day: number | null;
  num_requests_per_month: number | null;
}

// cost-gpt costs 0.000002 per input and 0.000008 per output token, with a 10% margin.
const estimate = (sent: SentRequest) => {
  const body = sent.body as EstimateBody;
  const input = body.input_tokens * 0.000002;
  const output = body.output_tokens * 0.000008;
  const margin = (input + output) * 0.1;
  const daily = body.num_requests_per_day;
  return jsonReply({
    ...body,
    cost_per_request: input + output + margin,
    input_cost_per_request: input,
    output_cost_per_request: output,
    margin_cost_per_request: margin,
    daily_cost: daily === null ? null : daily * (input + output + margin),
    daily_input_cost: daily === null ? null : daily * input,
    daily_output_cost: daily === null ? null : daily * output,
    daily_margin_cost: daily === null ? null : daily * margin,
    monthly_cost: null,
    monthly_input_cost: null,
    monthly_output_cost: null,
    monthly_margin_cost: null,
    input_cost_per_token: 0.000002,
    output_cost_per_token: 0.000008,
    provider: "openai",
  });
};

const ENTRIES: ModelEntry[] = [
  { id: "unset", model: "cost-gpt", input_tokens: 1000, output_tokens: 200 },
  {
    id: "zero",
    model: "cost-gpt",
    input_tokens: 0,
    output_tokens: 200,
    num_requests_per_day: 0,
    num_requests_per_month: 0,
  },
  { id: "daily", model: "cost-gpt", input_tokens: 1000, output_tokens: 200, num_requests_per_day: 50 },
];

afterEach(() => {
  vi.unstubAllGlobals();
});

it("pricingFormNullCounts: unset and zero request counts go out as null, a daily count as its number", async () => {
  const sent = stubFetch(estimate);
  const { result } = renderHook(() => useMultiCostEstimate("sk-cost-admin"));

  act(() => {
    for (const entry of ENTRIES) result.current.debouncedFetchForEntry(entry);
  });

  await waitFor(() => expect(sent).toHaveLength(3), { timeout: 3000 });
  expect(sent.map(({ method, path }) => `${method} ${path}`)).toEqual([
    "POST /cost/estimate",
    "POST /cost/estimate",
    "POST /cost/estimate",
  ]);
  expect(sent.map(({ body }) => body)).toEqual([
    {
      model: "cost-gpt",
      input_tokens: 1000,
      output_tokens: 200,
      num_requests_per_day: null,
      num_requests_per_month: null,
    },
    {
      model: "cost-gpt",
      input_tokens: 0,
      output_tokens: 200,
      num_requests_per_day: null,
      num_requests_per_month: null,
    },
    {
      model: "cost-gpt",
      input_tokens: 1000,
      output_tokens: 200,
      num_requests_per_day: 50,
      num_requests_per_month: null,
    },
  ]);
});

it("pricingFormNullCounts: the totals read the whole estimate and keep a null period total null", async () => {
  stubFetch(estimate);
  const { result } = renderHook(() => useMultiCostEstimate("sk-cost-admin"));

  act(() => {
    for (const entry of ENTRIES) result.current.debouncedFetchForEntry(entry);
  });

  await waitFor(
    () => expect(result.current.getMultiModelResult(ENTRIES).entries.every((row) => row.result !== null)).toBe(true),
    {
      timeout: 3000,
    },
  );
  const { totals } = result.current.getMultiModelResult(ENTRIES);
  expect(totals.cost_per_request).toBeCloseTo(0.00396 + 0.00176 + 0.00396, 8);
  expect(totals.margin_per_request).toBeCloseTo(0.00036 + 0.00016 + 0.00036, 8);
  expect(totals.daily_cost).toBeCloseTo(50 * 0.00396, 8);
  expect(totals.daily_margin).toBeCloseTo(50 * 0.00036, 8);
  expect(totals.monthly_cost).toBeNull();
  expect(totals.monthly_margin).toBeNull();
});
