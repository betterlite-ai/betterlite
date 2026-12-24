import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import { tagDauCall, tagMauCall, tagWauCall, userAgentSummaryCall } from "@/components/networking";
import PerUserUsage from "@/components/per_user_usage";
import { afterEach, beforeEach, expect, it, type MockInstance } from "vitest";
import { renderWithProviders, screen } from "../test-utils";
import { freezeBerlinWinter, jsonReply, stubFetch, thawClock } from "./usageFetch";

const TAGS = ["User-Agent: claude-cli/1.0", "User-Agent: curl/8.4.0"];
const REPEATED = "tag_filters=User-Agent%3A+claude-cli%2F1.0&tag_filters=User-Agent%3A+curl%2F8.4.0";

const perUserPage = {
  results: [
    {
      user_id: "alice",
      user_email: "alice@example.org",
      user_agent: "claude-cli/1.0",
      successful_requests: 7,
      failed_requests: 1,
      total_requests: 8,
      total_tokens: 900,
      spend: 0.25,
    },
  ],
  total_count: 1,
  page: 1,
  page_size: 50,
  total_pages: 1,
};

const answer = (path: string) =>
  path === "/tag/user-agent/per-user-analytics" ? jsonReply(perUserPage) : jsonReply({ results: [] });

let offset: MockInstance;

beforeEach(() => {
  offset = freezeBerlinWinter();
});

afterEach(() => {
  thawClock(offset);
});

it("usageAgentTagsRemainRepeated: agent activity repeats tag_filters where daily spend joins tags", async () => {
  const seen = stubFetch(answer);
  const today = new Date();

  await tagDauCall("sk-usage-session", today, undefined, TAGS);
  await tagWauCall("sk-usage-session", today, undefined, TAGS);
  await tagMauCall("sk-usage-session", today, undefined, TAGS);
  await userAgentSummaryCall("sk-usage-session", new Date(2026, 0, 14, 12), today, TAGS);
  await ENTITY_API.tag.aggregated({
    accessToken: "sk-usage-session",
    startTime: new Date(2026, 0, 14, 12),
    endTime: today,
    entityIds: TAGS,
  });

  expect(seen.map((sent) => sent.path)).toEqual([
    `/tag/dau?end_date=2026-01-16&${REPEATED}`,
    `/tag/wau?end_date=2026-01-16&${REPEATED}`,
    `/tag/mau?end_date=2026-01-16&${REPEATED}`,
    `/tag/summary?start_date=2026-01-14&end_date=2026-01-16&${REPEATED}`,
    "/tag/daily/activity/aggregated?start_date=2026-01-14&end_date=2026-01-16&tags=User-Agent%3A+claude-cli%2F1.0%2CUser-Agent%3A+curl%2F8.4.0&timezone=-60",
  ]);
});

it("usageAgentTagsRemainRepeated: the per-user table pages without dates and shows the fetched user", async () => {
  const seen = stubFetch(answer);

  renderWithProviders(
    <PerUserUsage
      accessToken="sk-usage-session"
      selectedTags={TAGS}
      formatAbbreviatedNumber={(value, places = 0) => value.toFixed(places)}
    />,
  );

  expect(await screen.findByText(perUserPage.results[0].user_email)).toBeInTheDocument();
  expect(screen.getByText(`$${perUserPage.results[0].spend.toFixed(4)}`)).toBeInTheDocument();
  expect(seen.map((sent) => sent.path)).toEqual([`/tag/user-agent/per-user-analytics?page=1&page_size=50&${REPEATED}`]);
});
