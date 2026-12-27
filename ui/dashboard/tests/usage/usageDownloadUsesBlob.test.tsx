import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import EntityUsageExportModal from "@/components/EntityUsageExport/EntityUsageExportModal";
import type { EntityType } from "@/components/EntityUsageExport/types";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi, type MockInstance } from "vitest";
import { chooseSelectOption, renderWithProviders, screen, waitFor } from "../test-utils";
import { freezeBerlinWinter, stubFetch, thawClock } from "./usageFetch";

const CSV =
  "date,entity_id,entity_alias,api_key,key_alias,user_id,user_email,model,spend,flat_cost,prompt_tokens,completion_tokens,api_requests,successful_requests,failed_requests,cache_read_input_tokens,cache_creation_input_tokens\r\n2026-01-14,team-north,North,dd91c1e3,north+ops,tara,tara@example.org,gpt-4o-mini,2.0,0.0,200,50,4,4,0,0,0\r\n";
const JSON_ROWS = '[{"date":"2026-01-14","entity_id":"team-north","user_id":"tara","spend":2.0}]';

const range = { from: new Date(2026, 0, 14, 12), to: new Date(2026, 0, 16, 12) };

// the proxy names its own file, and the page saves the body under the name it builds itself
const download = (text: string, type: string, filename: string) =>
  new Response(text, {
    headers: { "Content-Type": type, "Content-Disposition": `attachment; filename="${filename}"` },
  });

const renderModal = (entityType: EntityType) =>
  renderWithProviders(
    <EntityUsageExportModal
      isOpen
      onClose={vi.fn()}
      entityType={entityType}
      dateRange={range}
      onExport={(exportType, format) =>
        ENTITY_API[entityType].exportRows(
          {
            accessToken: "sk-usage-session",
            startTime: range.from,
            endTime: range.to,
            entityIds: ["team-north"],
          },
          exportType,
          format,
        )
      }
    />,
  );

let offset: MockInstance;
let anchorClick: MockInstance;
let created: Blob[];
let saved: string[];

beforeEach(() => {
  offset = freezeBerlinWinter();
  created = [];
  saved = [];
  vi.stubGlobal(
    "URL",
    class extends URL {
      static createObjectURL = vi.fn((blob: Blob) => {
        created.push(blob);
        return "blob:usage-export";
      });
      static revokeObjectURL = vi.fn();
    },
  );
  anchorClick = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
    saved.push(this.download);
  });
});

afterEach(() => {
  thawClock(offset);
  anchorClick.mockRestore();
});

it("usageDownloadUsesBlob: the CSV download is the HTTP body, byte for byte", async () => {
  const user = userEvent.setup();
  const seen = stubFetch(() => download(CSV, "text/csv; charset=utf-8", "team-usage-2026-01-14-2026-01-16-daily.csv"));
  renderModal("team");

  await user.click(screen.getByRole("button", { name: "Export CSV" }));

  await waitFor(() => expect(saved).toEqual(["team_usage_daily_2026-01-14_2026-01-16.csv"]));
  expect(seen.map((sent) => sent.path)).toEqual([
    "/team/daily/activity/export?start_date=2026-01-14&end_date=2026-01-16&team_ids=team-north&exclude_team_ids=litellm-dashboard&timezone=-60&export_type=daily&format=csv",
  ]);
  expect(created).toHaveLength(1);
  expect(await created[0].text()).toBe(CSV);
});

it("usageDownloadUsesBlob: the team modal offers the per-user JSON export and saves its body", async () => {
  const user = userEvent.setup();
  const seen = stubFetch(() =>
    download(JSON_ROWS, "application/json", "team-usage-2026-01-14-2026-01-16-daily_with_users.json"),
  );
  renderModal("team");

  await user.click(screen.getByRole("radio", { name: /Day-by-day breakdown by team and user/ }));
  await chooseSelectOption(user, screen.getByRole("combobox"), "JSON (includes metadata)");
  await user.click(screen.getByRole("button", { name: "Export JSON" }));

  await waitFor(() => expect(saved).toEqual(["team_usage_daily_with_users_2026-01-14_2026-01-16.json"]));
  expect(seen.map((sent) => sent.path)).toEqual([
    "/team/daily/activity/export?start_date=2026-01-14&end_date=2026-01-16&team_ids=team-north&exclude_team_ids=litellm-dashboard&timezone=-60&export_type=daily_with_users&format=json",
  ]);
  expect(await created[0].text()).toBe(JSON_ROWS);
});

it("usageDownloadUsesBlob: the user modal never offers the per-user export", () => {
  renderModal("user");

  expect(screen.getByRole("radio", { name: /Day-by-day breakdown by user and key/ })).toBeInTheDocument();
  expect(screen.queryByRole("radio", { name: /and user/ })).not.toBeInTheDocument();
});
