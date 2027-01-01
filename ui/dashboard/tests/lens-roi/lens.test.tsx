import { LensSetup } from "@/app/(dashboard)/lens/_components/LensSetup";
import { LensView } from "@/app/(dashboard)/lens/_components/LensView";
import type { LensList, Settings } from "@/app/(dashboard)/lens/_components/lensData";
import { LENS_WORKER_BUILD, WorkerSetup, workerSetupCommand } from "@/app/(dashboard)/lens/_components/WorkerSetup";
import { apiClient } from "@/components/networking";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { fireEvent, renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";
import { BASE, jsonReply, restoreProxy, SESSION, stubProxy, writes, type SentRequest } from "./lensRoiFetch";

const AUTH = `Bearer ${SESSION}`;
const FIRST_HASH = "a".repeat(64);
const RAW_KEY = "sk-analysis-secret-never-sent";
const CHECK_ID = "6f1c2a4e-8b3d-4c5e-9f70-1a2b3c4d5e6f";
const SLOW = { timeout: 5000 };
const NOT_ENABLED = "Agent tracing is not enabled. Set `tracing:` in general_settings and CLICKHOUSE_URL.";
const UNCONFIRMED =
  "Registration unavailable. Could not confirm cleanup. Check the Lens analysis key in Virtual Keys before retrying.";

const fullSettings: Settings = {
  source: "requests",
  service: "",
  agent_name: "",
  filters: [],
  lookback_hours: 24,
  sample_size: null,
  sample_percent: 100,
  team_id: "",
  execution_ids: [],
  name: "Refund follow-up",
  context: "Replies cite the refund policy and the order number.",
  model: "ui-review",
  monthly_budget: 100,
  enabled: false,
  interval_minutes: 30,
  concurrency: 8,
  checks: [{ id: CHECK_ID, instruction: "Find refunds promised without an order number", enabled: true }],
};

const analysisKeyBody = {
  key_alias: "Lens analysis",
  models: ["ui-review"],
  max_budget: 10,
  budget_duration: "1mo",
  metadata: { purpose: "lens" },
};

const registered = {
  token: "lens-one-time-token",
  worker: {
    id: "worker-one",
    name: "Lens worker",
    last_seen: "1970-01-01T00:00:00Z",
    scope: { all_teams: true, api_key_hash: "", team_id: "" },
    revoked: false,
    analysis_key_id: FIRST_HASH,
  },
};

type LensWorker = LensList["workers"][number];
const REVOKED = "Register a new worker instead of updating revoked access";
const SEEDED_HASH = "b".repeat(64);
const seededWorker: LensWorker = { ...registered.worker, analysis_key_id: SEEDED_HASH };

const failure = (detail: string, status: number) => jsonReply({ detail }, status);

const workerProxy = (register: () => Response, lens: () => Response) => (request: SentRequest) => {
  if (request.path === "/models") return jsonReply({ data: [{ id: "ui-review" }] });
  if (request.path === "/key/generate") return jsonReply({ key: RAW_KEY, token_id: FIRST_HASH });
  if (request.path === "/lens/workers/register") return register();
  if (request.path === "/lens") return lens();
  return jsonReply({});
};

// AnalysisAccessFields' model and monthly limit, then the dialog's primary action
const requestInstallCommand = async (user: ReturnType<typeof userEvent.setup>, action = "Get install command") => {
  await user.click(screen.getByRole("combobox", { name: "Analysis model" }));
  await user.click(await screen.findByRole("option", { name: "ui-review" }, SLOW));
  await user.clear(screen.getByLabelText("Monthly limit (USD)"));
  await user.type(screen.getByLabelText("Monthly limit (USD)"), "10");
  await user.click(screen.getByRole("button", { name: action }));
};

// Settings on a live worker, switched to generating a key, whose billing save the proxy refuses
const failBillingEdit = async (user: ReturnType<typeof userEvent.setup>, confirmed: LensWorker[]) => {
  const answer = workerProxy(
    () => jsonReply(registered),
    () => jsonReply({ lenses: [], workers: confirmed, tracing_enabled: false }),
  );
  const sent = stubProxy((request) => {
    if (request.method === "PUT") return failure(REVOKED, 409);
    if (request.path.startsWith("/key/list")) return jsonReply({ keys: [], total_pages: 0 });
    return answer(request);
  });
  const changed = vi.fn();
  const view = renderWithProviders(
    <WorkerSetup accessToken={SESSION} workers={[seededWorker]} onClose={vi.fn()} onChanged={changed} />,
  );
  await user.click(screen.getByRole("button", { name: "Settings" }));
  await user.click(screen.getByRole("switch", { name: "Use an existing virtual key" }));
  await requestInstallCommand(user, "Save analysis access");
  // onChanged runs only once the confirming read and any cleanup have finished
  await waitFor(() => expect(changed).toHaveBeenCalledOnce());
  expect(screen.getByRole("alert")).toHaveTextContent(REVOKED);
  return { sent, view };
};

beforeEach(() => {
  testQueryClient.clear();
  window.history.replaceState({}, "", "/lens/");
});
afterEach(restoreProxy);

it("lensFormAndBillingHash", async () => {
  const user = userEvent.setup();
  const setupSent = stubProxy((request) =>
    request.path === "/lens/preview/sample" ? failure(NOT_ENABLED, 501) : jsonReply({}),
  );
  // LensView saves an edit as PUT /lens/{id} with the settings LensSetup hands it
  const save = vi.fn((settings: Settings) => apiClient.put("/lens/lens-one", { accessToken: SESSION, body: settings }));
  const setup = renderWithProviders(
    <LensSetup
      initial={fullSettings}
      mode="edit"
      models={["ui-review"]}
      accessToken={SESSION}
      onClose={vi.fn()}
      onSave={save}
    />,
  );
  fireEvent.change(screen.getByRole("textbox", { name: "Investigation name" }), {
    target: { value: "Refund follow-up weekly" },
  });
  await user.click(screen.getByRole("button", { name: "Continue" }));
  await user.click(screen.getByRole("button", { name: "Continue" }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Save changes" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Save changes" }));
  await waitFor(() => expect(save).toHaveBeenCalledOnce());
  const previews = setupSent.filter((request) => request.path === "/lens/preview/sample");
  expect(previews.map((request) => request.body)).toContainEqual({
    offset: 0,
    as_of: expect.stringMatching(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/),
    settings: {
      source: "requests",
      service: "",
      agent_name: "",
      filters: [],
      sample_size: null,
      sample_percent: 100,
      team_id: "",
      execution_ids: [],
      name: "Preview",
      model: "preview",
      checks: [{ id: "preview", instruction: "Preview recorded activity" }],
    },
    lookback_hours: 24,
  });
  expect(writes(setupSent).filter((request) => request.path !== "/lens/preview/sample")).toEqual([
    { method: "PUT", path: "/lens/lens-one", auth: AUTH, body: { ...fullSettings, name: "Refund follow-up weekly" } },
  ]);
  setup.unmount();

  const sent = stubProxy(
    workerProxy(
      () => jsonReply(registered),
      () => jsonReply({ lenses: [], workers: [], tracing_enabled: false }),
    ),
  );
  renderWithProviders(<WorkerSetup accessToken={SESSION} workers={[]} onClose={vi.fn()} onChanged={vi.fn()} />);
  await requestInstallCommand(user);
  expect(await screen.findByRole("status", {}, SLOW)).toHaveTextContent("Waiting for your worker to connect");
  expect(writes(sent)).toEqual([
    { method: "POST", path: "/key/generate", auth: AUTH, body: analysisKeyBody },
    {
      method: "POST",
      path: "/lens/workers/register",
      auth: AUTH,
      body: { name: "Lens worker", analysis_key_id: FIRST_HASH },
    },
  ]);
  expect(JSON.stringify(sent)).not.toContain(RAW_KEY);
  expect(screen.queryByText(RAW_KEY)).not.toBeInTheDocument();
});

it("lensFailedRegistrationDoesNotDeleteUnknownKey", async () => {
  const user = userEvent.setup();
  const sent = stubProxy(
    workerProxy(
      () => failure("Registration unavailable", 500),
      () => failure("Lens needs a connected Postgres database", 503),
    ),
  );
  renderWithProviders(<WorkerSetup accessToken={SESSION} workers={[]} onClose={vi.fn()} onChanged={vi.fn()} />);
  await requestInstallCommand(user);
  await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent(UNCONFIRMED));
  expect(sent.map((request) => `${request.method} ${request.path}`)).toContain("GET /lens");
  expect(sent.filter((request) => request.path === "/key/delete")).toEqual([]);
  expect(screen.queryByRole("button", { name: "Copy Docker command" })).not.toBeInTheDocument();
});

it("lensFailedBillingEditDeletesOnlyUnreferencedKey", async () => {
  const user = userEvent.setup();
  const edited = [
    { method: "POST", path: "/key/generate", auth: AUTH, body: analysisKeyBody },
    {
      method: "PUT",
      path: `/lens/workers/${seededWorker.id}/billing-key`,
      auth: AUTH,
      body: { analysis_key_id: FIRST_HASH },
    },
  ];
  const cleanup = { method: "POST", path: "/key/delete", auth: AUTH, body: { keys: [FIRST_HASH] } };

  // the confirming read still shows the seeded billing key, so the new key is deleted after it
  const unchanged = await failBillingEdit(user, [seededWorker]);
  expect(writes(unchanged.sent)).toEqual([...edited, cleanup]);
  const order = unchanged.sent.map((request) => `${request.method} ${request.path}`);
  expect(order.indexOf("GET /lens")).toBeGreaterThan(order.indexOf(`PUT ${edited[1].path}`));
  expect(order.indexOf("GET /lens")).toBeLessThan(order.indexOf("POST /key/delete"));
  unchanged.view.unmount();
  restoreProxy();

  // a revoked worker naming the new hash does not keep it alive
  const revoked = await failBillingEdit(user, [{ ...seededWorker, analysis_key_id: FIRST_HASH, revoked: true }]);
  expect(writes(revoked.sent)).toEqual([...edited, cleanup]);
  revoked.view.unmount();
  restoreProxy();

  // a live worker already billing the new hash means the save landed, so the key stays
  const inUse = await failBillingEdit(user, [{ ...seededWorker, analysis_key_id: FIRST_HASH }]);
  expect(writes(inUse.sent)).toEqual(edited);
  expect(inUse.sent.map((request) => `${request.method} ${request.path}`)).toContain("GET /lens");
});

it("lensUnavailableActivity", async () => {
  const sent = stubProxy((request) => {
    if (request.path === "/lens") return jsonReply({ lenses: [], workers: [], tracing_enabled: false });
    if (request.path === "/lens/activity/available") return jsonReply({ traces: false, requests: false });
    return jsonReply({ data: [] });
  });
  renderWithProviders(<LensView accessToken={SESSION} />);
  expect(await screen.findByText("No recorded activity is available on this proxy.", {}, SLOW)).toBeVisible();
  expect(screen.getByRole("button", { name: "Connect worker" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "New investigation" })).toBeDisabled();
  expect(screen.queryByText(/Traces received|Request logs received|Worker connected/)).not.toBeInTheDocument();
  expect(sent.map((request) => request.path)).toContain("/lens/activity/available");
  expect(writes(sent)).toEqual([]);
  expect(sent.filter((request) => request.auth !== AUTH)).toEqual([]);
});

it("workerCommandUsesLocalBuild", async () => {
  const command = workerSetupCommand("https://proxy.example/o'brien", "lens-to'ken");
  expect(command).toBe(
    [
      "docker run -d --restart unless-stopped --read-only --cap-drop ALL",
      "  --tmpfs /tmp:rw,noexec,nosuid,size=1g",
      "  --security-opt no-new-privileges --add-host host.docker.internal:host-gateway",
      "  -e 'LITELLM_URL=https://proxy.example/o'\\''brien'",
      "  -e 'LENS_WORKER_TOKEN=lens-to'\\''ken'",
      "  betterlite-lens-worker:local",
    ].join(" \\\n"),
  );
  expect(LENS_WORKER_BUILD).toBe("docker compose -f packaging/lens/compose.build.yaml build lens-worker");

  const user = userEvent.setup();
  stubProxy(
    workerProxy(
      () => jsonReply(registered),
      () => jsonReply({ lenses: [], workers: [], tracing_enabled: false }),
    ),
  );
  renderWithProviders(<WorkerSetup accessToken={SESSION} workers={[]} onClose={vi.fn()} onChanged={vi.fn()} />);
  await requestInstallCommand(user);
  expect(await screen.findByLabelText("Worker build command", {}, SLOW)).toHaveTextContent(LENS_WORKER_BUILD);
  const preview = screen.getByLabelText("Docker command preview");
  expect(preview).toHaveTextContent(`LITELLM_URL=${BASE}`);
  expect(preview).toHaveTextContent("LENS_WORKER_TOKEN=lens-one-time-token");
  expect(preview).toHaveTextContent("betterlite-lens-worker:local");
  expect(preview.textContent).not.toMatch(/ghcr\.io|berriai|--platform/);
});
