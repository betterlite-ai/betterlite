import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import EntityUsageExportModal from "@/components/EntityUsageExport/EntityUsageExportModal";
import type { EntityType } from "@/components/EntityUsageExport/types";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi, type MockInstance } from "vitest";
import { chooseSelectOption, renderWithProviders, screen, waitFor } from "../test-utils";
import { freezeBerlinWinter, stubFetch, thawClock } from "./usageFetch";

const CSV =
  "date,entity_id,entity_alias,api_key,key_alias,user_id,user_email,model,spend,flat_cost,prompt_tokens,completion_tokens,api_requests,successful_requests,failed_requests,cache_read_input_tokens,cache_creation_input_tokens\r\n" +
  '2026-01-14,team-north,"North, Inc.",,,,,,2.0,0.0,200,60,4,4,0,0,0\r\n';
const JSON_ROWS = '[{"date":"2026-01-14","entity_id":"team-north","user_id":"tara","spend":2.0}]';
const taraKey = "dd91c1e3de06d75ce17f43c40fc12e89aaa7afd704cbc32026fa49640f0d4af6";
const teamExport = `/team/daily/activity/export?start_date=2026-01-14&end_date=2026-01-16&model=gpt-4o-mini&api_key=${taraKey}&team_ids=team-north%2Cteam-south&exclude_team_ids=litellm-dashboard&timezone=-60`;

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
            model: "gpt-4o-mini",
            apiKey: taraKey,
            entityIds: ["team-north", "team-south"],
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
let saved: { filename: string; href: string }[];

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
    saved.push({ filename: this.download, href: this.href });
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

  await waitFor(() =>
    expect(saved).toEqual([{ filename: "team_usage_daily_2026-01-14_2026-01-16.csv", href: "blob:usage-export" }]),
  );
  expect(seen.map((sent) => sent.path)).toEqual([`${teamExport}&export_type=daily&format=csv`]);
  expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:usage-export");
  expect(created).toHaveLength(1);
  expect(created[0].type).toMatch(/^text\/csv/);
  expect(new Uint8Array(await created[0].arrayBuffer())).toEqual(new TextEncoder().encode(CSV));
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

  await waitFor(() =>
    expect(saved).toEqual([
      { filename: "team_usage_daily_with_users_2026-01-14_2026-01-16.json", href: "blob:usage-export" },
    ]),
  );
  expect(seen.map((sent) => sent.path)).toEqual([`${teamExport}&export_type=daily_with_users&format=json`]);
  expect(created[0].type).toBe("application/json");
  expect(await created[0].text()).toBe(JSON_ROWS);
});

it.each(["team", "tag", "organization", "customer", "agent"] as const)(
  "usageDownloadUsesBlob: %s supports all four breakdowns",
  (entity) => {
    renderModal(entity);
    expect(screen.getAllByRole("radio")).toHaveLength(4);
    expect(screen.getByRole("radio", { name: /and user/ })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: /and model/ })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: /and key/ })).toBeInTheDocument();
  },
);

it("usageDownloadUsesBlob: the user modal never offers the per-user export", () => {
  renderModal("user");

  expect(screen.getAllByRole("radio")).toHaveLength(3);
  expect(screen.getByRole("radio", { name: /Day-by-day breakdown by user and key/ })).toBeInTheDocument();
  expect(screen.queryByRole("radio", { name: /and user/ })).not.toBeInTheDocument();
});
