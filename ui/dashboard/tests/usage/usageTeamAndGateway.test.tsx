import TeamUserSpendCard from "@/app/(dashboard)/usage/_components/components/EntityUsage/TeamUserSpendCard";
import { topGatewayRoutes, type GatewayActivity } from "@/app/(dashboard)/usage/_components/components/gatewayActivity";
import { gatewayDailyActivityCall, tagListCall } from "@/components/networking";
import { getSpendString } from "@/utils/dataUtils";
import { afterEach, beforeEach, expect, it, type MockInstance } from "vitest";
import { renderWithProviders, screen, within } from "../test-utils";
import { freezeBerlinWinter, jsonReply, stubFetch, thawClock } from "./usageFetch";

const member = {
  team_id: "team-north",
  team_alias: "North",
  user_id: "tara",
  user_alias: null,
  user_email: "tara@example.org",
  spend: 2.125,
  api_requests: 7,
  successful_requests: 6,
  failed_requests: 1,
  prompt_tokens: 120,
  completion_tokens: 90,
  total_tokens: 210,
};
const startTime = new Date(2026, 0, 14, 12);
const endTime = new Date(2026, 0, 16, 12);
const accessToken = "sk-usage-session";
let offset: MockInstance;

beforeEach(() => {
  offset = freezeBerlinWinter();
});

afterEach(() => {
  thawClock(offset);
});

it("the team card waits for a selection and shows the fetched member's totals", async () => {
  const seen = stubFetch(() => jsonReply({ start_date: "2026-01-14", end_date: "2026-01-16", results: [member] }));
  const props = { accessToken, startTime, endTime };
  const { rerender } = renderWithProviders(<TeamUserSpendCard {...props} teamIds={[]} />);
  expect(screen.getByText("Select a team to see spend per user")).toBeInTheDocument();
  expect(seen).toHaveLength(0);

  rerender(<TeamUserSpendCard {...props} teamIds={["team-north", "team-south"]} />);
  const row = within(await screen.findByRole("row", { name: /tara@example.org/ }));
  expect(row.getByText(member.team_alias)).toBeInTheDocument();
  expect(row.getByText(getSpendString(member.spend, 4))).toBeInTheDocument();
  for (const count of [member.api_requests, member.successful_requests, member.failed_requests, member.total_tokens]) {
    expect(row.getByText(count.toLocaleString())).toBeInTheDocument();
  }
  expect(seen.map((sent) => sent.path)).toEqual([
    "/team/spend/by_user?start_date=2026-01-14&end_date=2026-01-16&team_ids=team-north%2Cteam-south",
  ]);
});

it("the gateway breakdown and available tags use the page dates without team filters", async () => {
  const gateway: GatewayActivity = {
    total_successful_requests: 8,
    total_failed_requests: 1,
    by_date: [{ date: "2026-01-15", successful_requests: 8, failed_requests: 1 }],
    by_route: [
      { category: "llm", route: "/v1/chat/completions", successful_requests: 6, failed_requests: 0 },
      { category: "mcp", route: "/tools", successful_requests: 2, failed_requests: 1 },
    ],
  };
  const seen = stubFetch((path) => jsonReply(path === "/tag/list" ? [{ name: "prod", models: null }] : gateway));
  const activity: GatewayActivity = await gatewayDailyActivityCall(accessToken, startTime, endTime);
  const tags = await tagListCall(accessToken, startTime, endTime);
  expect(activity.by_date).toEqual(gateway.by_date);
  expect(topGatewayRoutes(activity)).toEqual([
    { route: "/v1/chat/completions", successful_requests: 6, failed_requests: 0 },
    { route: "mcp/tools", successful_requests: 2, failed_requests: 1 },
  ]);
  expect(Object.values(tags).map((tag) => tag.name)).toEqual(["prod"]);
  expect(seen.map((sent) => sent.path)).toEqual([
    "/gateway/daily/activity?start_date=2026-01-14&end_date=2026-01-16",
    "/tag/list?start_date=2026-01-14&end_date=2026-01-16",
  ]);
});
