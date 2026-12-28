import { ENTITY_API } from "@/app/(dashboard)/usage/_components/components/EntityUsage/entityFetchFns";
import EntityUsageExportModal from "@/components/EntityUsageExport/EntityUsageExportModal";
import type { EntityType } from "@/components/EntityUsageExport/types";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi, type MockInstance } from "vitest";
import { chooseSelectOption, renderWithProviders, screen, waitFor } from "../test-utils";
import { freezeBerlinWinter, stubFetch, thawClock } from "./usageFetch";

const CSV_HEADER =
  "date,entity_id,entity_alias,api_key,key_alias,user_id,user_email,model,spend,flat_cost,prompt_tokens,completion_tokens,api_requests,successful_requests,failed_requests,cache_read_input_tokens,cache_creation_input_tokens\r\n";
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
            entityIds: entityType === "team" ? ["team-north", "team-south"] : [],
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

it.each([
  { scope: "daily", model: "" },
  { scope: "daily_with_models", model: "gpt-4o-mini" },
])("usageDownloadUsesBlob: the $scope CSV download is the HTTP body, byte for byte", async ({ scope, model }) => {
  const user = userEvent.setup();
  const csv = CSV_HEADER + `2026-01-14,team-north,"North, Inc.",,,,,${model},2.0,0.0,200,60,4,4,0,0,0\r\n`;
  const seen = stubFetch(() =>
    download(csv, "text/csv; charset=utf-8", `team-usage-2026-01-14-2026-01-16-${scope}.csv`),
  );
  renderModal("team");

  if (scope === "daily_with_models") await user.click(screen.getByRole("radio", { name: /and model/ }));
  await user.click(screen.getByRole("button", { name: "Export CSV" }));

  await waitFor(() =>
    expect(saved).toEqual([{ filename: `team_usage_${scope}_2026-01-14_2026-01-16.csv`, href: "blob:usage-export" }]),
  );
  expect(seen.map((sent) => sent.path)).toEqual([`${teamExport}&export_type=${scope}&format=csv`]);
  expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:usage-export");
  expect(created).toHaveLength(1);
  expect(created[0].type).toMatch(/^text\/csv/);
  expect(await downloadBytes(created[0])).toEqual(new TextEncoder().encode(csv));
});

it.each([
  { scope: "daily_with_users", label: /and user/, fields: { user_id: "tara", user_email: "tara@example.org" } },
  { scope: "daily_with_keys", label: /and key/, fields: { api_key: taraKey, key_alias: "Tara North" } },
])("usageDownloadUsesBlob: the team modal saves the $scope JSON body", async ({ scope, label, fields }) => {
  const user = userEvent.setup();
  const rows = JSON.stringify([{ date: "2026-01-14", entity_id: "team-north", ...fields, spend: 2 }]);
  const seen = stubFetch(() => download(rows, "application/json", `team-usage-2026-01-14-2026-01-16-${scope}.json`));
  renderModal("team");

  await user.click(screen.getByRole("radio", { name: label }));
  await chooseSelectOption(user, screen.getByRole("combobox"), "JSON (includes metadata)");
  await user.click(screen.getByRole("button", { name: "Export JSON" }));

  await waitFor(() =>
    expect(saved).toEqual([{ filename: `team_usage_${scope}_2026-01-14_2026-01-16.json`, href: "blob:usage-export" }]),
  );
  expect(seen.map((sent) => sent.path)).toEqual([`${teamExport}&export_type=${scope}&format=json`]);
  expect(created[0].type).toBe("application/json");
  expect(await downloadBytes(created[0])).toEqual(new TextEncoder().encode(rows));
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

// jsdom exposes the bytes of a downloaded Blob through FileReader.
function downloadBytes(blob: Blob): Promise<Uint8Array> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(reader.error);
    reader.onload = () => resolve(new Uint8Array(reader.result as ArrayBuffer));
    reader.readAsArrayBuffer(blob);
  });
}
