import ROICalculatorView from "@/app/(dashboard)/roi-calculator/_components/ROICalculatorView";
import type { ROISettings } from "@/app/(dashboard)/roi-calculator/_components/roiCalculatorData";
import ROISettingsPanel from "@/app/(dashboard)/roi-calculator/_components/ROISettingsPanel";
import userEvent from "@testing-library/user-event";
import type { ReactNode } from "react";
import { afterEach, beforeEach, expect, it, vi, type MockInstance } from "vitest";
import { renderWithProviders, screen, waitFor, within } from "../test-utils";
import { jsonReply, restoreProxy, SESSION, stubProxy, writes } from "./lensRoiFetch";

vi.mock("@/components/ui/chart", () => ({
  ChartContainer: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  ChartLegend: () => null,
  ChartLegendContent: () => null,
  ChartTooltip: () => null,
  ChartTooltipContent: () => null,
}));
vi.mock("recharts", () => ({
  Bar: () => null,
  CartesianGrid: () => null,
  ComposedChart: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  Line: () => null,
  XAxis: () => null,
  YAxis: () => null,
}));

const AUTH = `Bearer ${SESSION}`;
const SLOW = { timeout: 5000 };

const savedSettings: ROISettings = {
  github_api_url: "https://github.invalid/api/v3",
  repos: [],
  estimator_model: "ui-review",
  estimator_prompt: "Estimate the engineering hours from the pull request metadata.",
  backfill_days: 30,
  update_interval_minutes: 360,
  identity_map: {},
  has_github_token: true,
  has_estimator_key: true,
  default_prompt: "Estimate hours.",
  available_models: ["ui-review"],
  ready: false,
};

const form = {
  github_api_url: "https://github.invalid/api/v3",
  repos: [],
  estimator_model: "ui-review",
  estimator_prompt: "Estimate the engineering hours from the pull request metadata.",
  backfill_days: 30,
  update_interval_minutes: 360,
};

const idleStatus = {
  running: false,
  phase: "idle",
  stage: "Idle",
  done: 0,
  total: 0,
  estimated: 0,
  reused: 0,
  needs_attention: 0,
  error: null,
};

// the proxy builds the demo from its own UTC today, so the page shows these dates as they arrive
const sample = {
  id: null,
  mode: "demo",
  start: "2026-11-26",
  end: "2026-12-25",
  synced_at: "2026-12-25T09:00:00Z",
  repos: ["example/gateway"],
  estimator_model: "sample-estimator",
  estimator_prompt: "Estimate hours.",
  warnings: [],
  effort_basis: "without_ai",
  metrics: {
    matched_spend: 18,
    output_hours: 6,
    total_spend: 24,
    total_output_hours: 6,
    excluded_spend: 6,
    cost_per_hour: 3,
    hours_per_dollar: 1 / 3,
    merged_prs: 1,
    estimated_prs: 1,
    matched_prs: 1,
    cohort_people: 1,
    people_with_prs: 1,
    pending_prs: 0,
  },
  people: [
    {
      id: "riley@example.com",
      email: "riley@example.com",
      logins: ["riley"],
      spend: 18,
      hours: 6,
      prs: 1,
      estimated_prs: 1,
      pending_prs: 0,
      match_methods: ["profile email"],
      eligible: true,
      cost_per_hour: 3,
    },
  ],
  pulls: [
    {
      repo: "example/gateway",
      number: 7,
      title: "Retry failed deployments once",
      url: "https://github.com/example/gateway/pull/7",
      login: "riley",
      emails: ["riley@example.com"],
      profile_email: "riley@example.com",
      merged_at: "2026-12-20T00:00:00Z",
      head_sha: "abc123",
      additions: 40,
      deletions: 4,
      changed_files: 3,
      commit_count: 2,
      incomplete_metadata: false,
      estimate: {
        status: "estimated",
        hours: 6,
        reasoning: "Added a retry path and its tests.",
        model: "sample-estimator",
        evidence_source: "pr_metadata",
        effort_basis: "without_ai",
        cached: false,
      },
      cache_key: "sample",
      email: "riley@example.com",
      match_method: "profile email",
      matched: true,
    },
  ],
  trend: [{ date: "2026-12-20", spend: 18, hours: 6, prs: 1 }],
};

let created: Blob[];
let downloads: string[];
let anchorClick: MockInstance;

beforeEach(() => {
  created = [];
  downloads = [];
  anchorClick = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
    downloads.push(this.download);
  });
});
afterEach(() => {
  anchorClick.mockRestore();
  restoreProxy();
});

it("roiSecretPresenceAndBodylessActions", async () => {
  const user = userEvent.setup();
  const reset = { ...savedSettings, repos: [] };
  const sent = stubProxy((request) =>
    jsonReply(request.path === "/roi-calculator/setup/reset" ? reset : savedSettings),
  );
  const onSaved = vi.fn();
  const onReset = vi.fn();
  renderWithProviders(
    <ROISettingsPanel
      accessToken={SESSION}
      initialSettings={savedSettings}
      onboarding={false}
      onSaved={onSaved}
      onReset={onReset}
      onStartSync={vi.fn()}
      readOnly={false}
      syncDisabled={false}
    />,
  );
  // saved secrets show only as presence, never as values
  expect(screen.getByLabelText("GitHub token")).toHaveAttribute("placeholder", "Token saved");
  expect(screen.getByLabelText("GitHub token")).toHaveValue("");
  await user.click(screen.getByText("Advanced settings"));
  expect(screen.getByLabelText("Estimator API key")).toHaveAttribute("placeholder", "Key saved");
  expect(screen.getByLabelText("Estimator API key")).toHaveValue("");

  await user.click(screen.getByRole("button", { name: "Save settings" }));
  await waitFor(() => expect(onSaved).toHaveBeenCalledTimes(1));
  await user.click(screen.getByRole("checkbox", { name: "Clear saved GitHub token" }));
  await user.click(screen.getByRole("checkbox", { name: "Use gateway admin key instead" }));
  await user.click(screen.getByRole("button", { name: "Save settings" }));
  await waitFor(() => expect(onSaved).toHaveBeenCalledTimes(2));

  await user.click(screen.getByRole("button", { name: "Restart setup" }));
  const dialog = within(await screen.findByRole("dialog"));
  await user.click(dialog.getByRole("button", { name: "Restart setup" }));
  await waitFor(() => expect(onReset).toHaveBeenCalledWith(reset));

  expect(writes(sent)).toEqual([
    { method: "PUT", path: "/roi-calculator/settings", auth: AUTH, body: form },
    {
      method: "PUT",
      path: "/roi-calculator/settings",
      auth: AUTH,
      body: { ...form, estimator_key: null, github_token: null },
    },
    { method: "POST", path: "/roi-calculator/setup/reset", auth: AUTH, body: undefined },
  ]);
});

it("roiDemoAndCsv", async () => {
  const user = userEvent.setup();
  const sent = stubProxy((request) => {
    if (request.path === "/roi-calculator/settings") return jsonReply({ ...savedSettings, has_github_token: false });
    if (request.path === "/roi-calculator/report") return jsonReply({ report: null });
    if (request.path === "/roi-calculator/report?mode=demo") return jsonReply({ report: sample });
    return jsonReply(idleStatus);
  });
  vi.stubGlobal(
    "URL",
    class extends URL {
      static createObjectURL = vi.fn((blob: Blob) => {
        created.push(blob);
        return "blob:roi-people";
      });
      static revokeObjectURL = vi.fn();
    },
  );
  renderWithProviders(<ROICalculatorView accessToken={SESSION} />);
  await user.click(await screen.findByRole("button", { name: "Preview sample report" }, SLOW));
  expect(await screen.findByText("Example data only. No GitHub or model requests were made.")).toBeVisible();
  expect(screen.getByText("2026-11-26 through 2026-12-25 · UTC")).toBeInTheDocument();
  expect(screen.getByText("$3.00")).toBeInTheDocument();

  await user.click(screen.getByRole("tab", { name: "People" }));
  expect(screen.getAllByText("riley@example.com")).not.toHaveLength(0);
  await user.click(screen.getByRole("button", { name: "Export CSV" }));
  await waitFor(() => expect(downloads).toEqual(["betterlite-roi.csv"]));
  expect(created).toHaveLength(1);
  expect(created[0].type).toBe("text/csv;charset=utf-8");
  // jsdom's Blob has no text(), so the bytes come back through FileReader
  const reader = new FileReader();
  const csv = new Promise<string>((resolve) => {
    reader.onload = () => resolve(String(reader.result));
  });
  reader.readAsText(created[0]);
  expect(await csv).toContain("riley@example.com");

  const reads = sent.map((request) => request.path).filter((path) => path !== "/roi-calculator/sync");
  expect(reads).toEqual(["/roi-calculator/settings", "/roi-calculator/report", "/roi-calculator/report?mode=demo"]);
  expect(writes(sent)).toEqual([]);
  expect(sent.filter((request) => request.auth !== AUTH)).toEqual([]);
});
