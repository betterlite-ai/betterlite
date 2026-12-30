import { useMultiCostEstimate } from "@/app/(dashboard)/cost-tracking/_components/pricing_calculator/use_multi_cost_estimate";
import { useDiscountConfig } from "@/app/(dashboard)/cost-tracking/_components/use_discount_config";
import { useMarginConfig } from "@/app/(dashboard)/cost-tracking/_components/use_margin_config";
import { getUiConfig, setGlobalLitellmHeaderName } from "@/components/networking";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "../test-utils";
import { jsonReply, stubFetch, type SentRequest } from "./costFetch";

const AUTH = { "Content-Type": "application/json", "x-litellm-api-key": "Bearer sk-cost-admin" };
const GATEWAY = "https://gateway.example";

// Each PATCH replaces the stored map and each GET reads it back under values, as the proxy does.
const settingsStore = (initial: Record<string, unknown>) => {
  let stored = initial;
  return (request: SentRequest) => {
    if (request.method === "PATCH") stored = request.body as Record<string, unknown>;
    return jsonReply({ values: stored });
  };
};

// The dashboard learns its API base and root path from the proxy's well-known UI config, as it does behind a reverse proxy.
beforeEach(async () => {
  stubFetch(() => jsonReply({ server_root_path: "/litellm", proxy_base_url: GATEWAY }));
  await getUiConfig();
  setGlobalLitellmHeaderName("x-litellm-api-key");
});

afterEach(() => {
  setGlobalLitellmHeaderName();
  vi.unstubAllGlobals();
});

it("costControlsUseDiscoveredBase: a zero discount edit saves 0 and reads back", async () => {
  const sent = stubFetch(settingsStore({ openai: 0.25 }));
  const { result } = renderHook(() => useDiscountConfig({ accessToken: "sk-cost-admin" }));

  await act(async () => {
    await result.current.fetchDiscountConfig();
  });
  expect(result.current.discountConfig).toEqual({ openai: 0.25 });
  await act(async () => {
    await result.current.handleDiscountChange("openai", "0");
  });

  const path = "/litellm/config/cost_discount_config";
  expect(sent).toEqual([
    { method: "GET", origin: GATEWAY, path, headers: AUTH, body: null },
    { method: "PATCH", origin: GATEWAY, path, headers: AUTH, body: { openai: 0 } },
    { method: "GET", origin: GATEWAY, path, headers: AUTH, body: null },
  ]);
  expect(result.current.discountConfig).toEqual({ openai: 0 });
});

it("costControlsUseDiscoveredBase: a margin with a fixed amount saves and reads back", async () => {
  const sent = stubFetch(settingsStore({ openai: 0.5 }));
  const { result } = renderHook(() => useMarginConfig({ accessToken: "sk-cost-admin" }));

  await act(async () => {
    await result.current.fetchMarginConfig();
  });
  await act(async () => {
    await result.current.saveMarginConfig({ openai: { percentage: 0.5, fixed_amount: 0.25 } });
  });

  const path = "/litellm/config/cost_margin_config";
  expect(sent).toEqual([
    { method: "GET", origin: GATEWAY, path, headers: AUTH, body: null },
    {
      method: "PATCH",
      origin: GATEWAY,
      path,
      headers: AUTH,
      body: { openai: { percentage: 0.5, fixed_amount: 0.25 } },
    },
    { method: "GET", origin: GATEWAY, path, headers: AUTH, body: null },
  ]);
  expect(result.current.marginConfig).toEqual({ openai: { percentage: 0.5, fixed_amount: 0.25 } });
});

it("costControlsUseDiscoveredBase: the calculator posts its estimate with the custom header", async () => {
  const sent = stubFetch(({ body }) => jsonReply({ ...(body as Record<string, unknown>), provider: "openai" }));
  const { result } = renderHook(() => useMultiCostEstimate("sk-cost-admin"));

  act(() => {
    result.current.debouncedFetchForEntry({ id: "unset", model: "cost-gpt", input_tokens: 1000, output_tokens: 200 });
  });

  await waitFor(() => expect(sent).toHaveLength(1), { timeout: 3000 });
  expect(sent).toEqual([
    {
      method: "POST",
      origin: GATEWAY,
      path: "/litellm/cost/estimate",
      headers: AUTH,
      body: {
        model: "cost-gpt",
        input_tokens: 1000,
        output_tokens: 200,
        num_requests_per_day: null,
        num_requests_per_month: null,
      },
    },
  ]);
});
