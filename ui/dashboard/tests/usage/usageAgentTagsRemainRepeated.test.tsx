import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import { tagDauCall, tagMauCall, tagWauCall, userAgentSummaryCall } from "@/components/networking";
import PerUserUsage from "@/components/per_user_usage";
import UserAgentActivity from "@/components/user_agent_activity";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, type MockInstance } from "vitest";
import { chooseSelectOption, renderWithProviders, screen, waitFor } from "../test-utils";
import { freezeBerlinWinter, jsonReply, stubFetch, thawClock } from "./usageFetch";

const TAGS = ["User-Agent: claude-cli/1.0", "User-Agent: curl/8.4.0"];
const REPEATED = "tag_filters=User-Agent%3A+claude-cli%2F1.0&tag_filters=User-Agent%3A+curl%2F8.4.0";

const perUserPage = {
  results: [
    {
      user_id: "alice",
      user_email: "alice@example.org",
      user_agent: TAGS[0],
      successful_requests: 7,
      failed_requests: 1,
      total_requests: 8,
      total_tokens: 900,
      spend: 0.25,
    },
  ],
  total_count: 51,
  page: 1,
  page_size: 50,
  total_pages: 2,
};

let offset: MockInstance;

beforeEach(() => {
  offset = freezeBerlinWinter();
});

afterEach(() => {
  thawClock(offset);
});

it("usageAgentTagsRemainRepeated: agent activity repeats tag_filters where daily spend joins tags", async () => {
  const seen = stubFetch(() => jsonReply({ results: [] }));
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

it("usageAgentTagsRemainRepeated: selecting two agents scopes the summary while active users count back from today", async () => {
  const user = userEvent.setup();
  const summary = {
    tag: TAGS[0],
    unique_users: 2,
    total_requests: 7,
    successful_requests: 6,
    failed_requests: 1,
    total_tokens: 210,
    total_spend: 1.75,
  };
  const seen = stubFetch((path, { query }) => {
    if (path === "/tag/distinct") return jsonReply({ results: TAGS.map((tag) => ({ tag })) });
    if (path === "/tag/summary" && query.getAll("tag_filters").length === 2) return jsonReply({ results: [summary] });
    return jsonReply({ results: [] });
  });
  renderWithProviders(
    <UserAgentActivity
      accessToken="sk-usage-session"
      userRole="Admin"
      dateValue={{ from: new Date(2026, 0, 14, 12), to: new Date(2026, 0, 15, 12) }}
    />,
  );
  const picker = screen.getByPlaceholderText("All User Agents");
  await chooseSelectOption(user, picker, "claude-cli/1.0");
  await user.keyboard("{Escape}");
  await chooseSelectOption(user, picker, "curl/8.4.0");
  await user.keyboard("{Escape}");

  expect(await screen.findByText(`$${summary.total_spend.toFixed(4)}`)).toBeInTheDocument();
  expect(screen.getByText(String(summary.total_tokens))).toBeInTheDocument();
  await waitFor(() =>
    expect(seen.map((sent) => sent.path)).toEqual(
      expect.arrayContaining([
        "/tag/distinct",
        `/tag/dau?end_date=2026-01-16&${REPEATED}`,
        `/tag/wau?end_date=2026-01-16&${REPEATED}`,
        `/tag/mau?end_date=2026-01-16&${REPEATED}`,
        `/tag/summary?start_date=2026-01-14&end_date=2026-01-15&${REPEATED}`,
      ]),
    ),
  );
});

it("usageAgentTagsRemainRepeated: the per-user table pages without dates and shows the fetched user", async () => {
  const user = userEvent.setup();
  const bob = {
    ...perUserPage.results[0],
    user_id: "bob",
    user_email: "bob@example.org",
    user_agent: TAGS[1],
    spend: 0.75,
  };
  const seen = stubFetch((_, { query }) =>
    jsonReply(query.get("page") === "2" ? { ...perUserPage, page: 2, results: [bob] } : perUserPage),
  );

  renderWithProviders(
    <PerUserUsage
      accessToken="sk-usage-session"
      selectedTags={TAGS}
      formatAbbreviatedNumber={(value, places = 0) => value.toFixed(places)}
    />,
  );

  expect(await screen.findByText(perUserPage.results[0].user_email)).toBeInTheDocument();
  expect(screen.getByText(`$${perUserPage.results[0].spend.toFixed(4)}`)).toBeInTheDocument();
  await user.click(screen.getByTestId("pagination-next"));
  expect(await screen.findByText(bob.user_email)).toBeInTheDocument();
  expect(screen.getByText(`$${bob.spend.toFixed(4)}`)).toBeInTheDocument();
  expect(screen.getByTestId("pagination-next")).toBeDisabled();
  expect(seen.map((sent) => sent.path)).toEqual([
    `/tag/user-agent/per-user-analytics?page=1&page_size=50&${REPEATED}`,
    `/tag/user-agent/per-user-analytics?page=2&page_size=50&${REPEATED}`,
  ]);
});
