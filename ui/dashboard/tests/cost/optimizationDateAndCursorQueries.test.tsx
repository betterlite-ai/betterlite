import PromptCachingRequestsTable from "@/app/(dashboard)/cost-optimization/_components/PromptCachingRequestsTable";
import { benchmarksWindow } from "@/app/(dashboard)/cost-optimization/_components/useAutoRouterBenchmarks";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";
import { jsonReply, stubFetch } from "./costFetch";

// A browser five hours west of UTC: its local day trails the UTC day from 19:00 local time on.
const westOfUtcDay = (date: Date) => new Date(date.getTime() - 5 * 60 * 60 * 1000).toISOString().slice(0, 10);
const endingToday = { from: new Date("2026-01-09T17:00:00Z"), to: new Date("2026-01-15T17:00:00Z") };

const ROW = {
  request_id: "req-cache-1",
  start_time: "2026-01-12T09:00:00Z",
  model: "claude-cache",
  gateway_injected: true,
  cache_read_tokens: 1200,
  cache_creation_tokens: 300,
  spend: 0.0042,
  net_savings: 0.0017,
};
const CURSOR = { start_time: "2026-01-12T09:00:00.123456Z", request_id: "req-cache-1" };

afterEach(() => {
  testQueryClient.clear();
  vi.unstubAllGlobals();
});

it("optimizationDateAndCursorQueries: a range ending today reaches the UTC day once UTC midnight has passed", () => {
  const afterUtcMidnight = new Date("2026-01-16T00:00:00Z");
  expect(benchmarksWindow(endingToday, afterUtcMidnight, westOfUtcDay)).toEqual({
    start_date: "2026-01-09",
    end_date: "2026-01-16",
  });
});

it("optimizationDateAndCursorQueries: the local end date stays until UTC midnight", () => {
  const beforeUtcMidnight = new Date("2026-01-15T23:59:59.999Z");
  expect(benchmarksWindow(endingToday, beforeUtcMidnight, westOfUtcDay)).toEqual({
    start_date: "2026-01-09",
    end_date: "2026-01-15",
  });
});

it("optimizationDateAndCursorQueries: a range that ended before today never gains a day", () => {
  const afterUtcMidnight = new Date("2026-01-16T00:00:00Z");
  const endedYesterday = { from: endingToday.from, to: new Date("2026-01-14T17:00:00Z") };
  expect(benchmarksWindow(endedYesterday, afterUtcMidnight, westOfUtcDay)).toEqual({
    start_date: "2026-01-09",
    end_date: "2026-01-14",
  });
  expect(benchmarksWindow({ from: endingToday.from }, afterUtcMidnight, westOfUtcDay)).toEqual({});
});

it("optimizationDateAndCursorQueries: the caching table sends ISO day bounds, page size ten, the filter and the returned cursor pair", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    jsonReply(
      path.includes("cursor_request_id")
        ? { requests: [], has_more: false, next_cursor: null, page_size: 10 }
        : { requests: [ROW], has_more: true, next_cursor: CURSOR, page_size: 10 },
    ),
  );
  const pastRange = { from: new Date(2026, 0, 10, 12), to: new Date(2026, 0, 12, 12) };
  renderWithProviders(<PromptCachingRequestsTable accessToken="sk-cost-admin" dateValue={pastRange} />);

  await screen.findByText("req-cache-1");
  await user.click(screen.getByRole("button", { name: "Go to next page" }));
  await screen.findByText("No matching prompt caching requests in this range");
  await user.click(screen.getByRole("tab", { name: "Cache hits" }));

  await waitFor(() => expect(sent).toHaveLength(3));
  const requestsWindow =
    "/cost_optimization/prompt_caching/requests?start_date=2026-01-10T00%3A00%3A00.000Z&end_date=2026-01-12T23%3A59%3A59.999Z";
  expect(sent.map(({ path }) => path)).toEqual([
    `${requestsWindow}&filter=all&page_size=10`,
    `${requestsWindow}&filter=all&page_size=10&cursor_start_time=2026-01-12T09%3A00%3A00.123456Z&cursor_request_id=req-cache-1`,
    `${requestsWindow}&filter=hits&page_size=10`,
  ]);
  expect(sent[0].headers).toEqual({ "Content-Type": "application/json", Authorization: "Bearer sk-cost-admin" });
});
