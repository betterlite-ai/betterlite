import CloudZeroExportModal from "@/components/cloudzero_export_modal";
import { toast } from "@/lib/toast";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "../test-utils";
import { jsonReply, stubFetch, type SentRequest } from "./costFetch";

vi.mock("@/lib/toast", () => ({ toast: { success: vi.fn(), fromError: vi.fn(), info: vi.fn() } }));

// GET /cloudzero/settings answers 200 with every field null until CloudZero is set up.
const UNCONFIGURED = { api_key_masked: null, connection_id: null, timezone: null, status: null };

const calls = (sent: SentRequest[]) => sent.map(({ method, path }) => `${method} ${path}`);

afterEach(() => {
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

it("cloudzeroEmptySettingsInit: null settings keep the form and the first save posts /cloudzero/init", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    path === "/cloudzero/settings" ? jsonReply(UNCONFIGURED) : jsonReply({ message: "ok", status: "success" }),
  );
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  fireEvent.change(await screen.findByLabelText("CloudZero API Key"), { target: { value: "cz-key-123456789" } });
  expect(screen.queryByText("Existing CloudZero Configuration")).not.toBeInTheDocument();
  fireEvent.change(screen.getByLabelText("Connection ID"), { target: { value: "conn-new" } });
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  await waitFor(() =>
    expect(calls(sent)).toEqual(["GET /cloudzero/settings", "POST /cloudzero/init", "POST /cloudzero/export"]),
  );
  expect(sent[1].body).toEqual({ api_key: "cz-key-123456789", connection_id: "conn-new", timezone: "UTC" });
});

it("cloudzeroEmptySettingsInit: a rejected init stops before the export", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    path === "/cloudzero/init" ? jsonReply({ detail: "invalid CloudZero key" }, 400) : jsonReply(UNCONFIGURED),
  );
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  fireEvent.change(await screen.findByLabelText("CloudZero API Key"), { target: { value: "cz-key-123456789" } });
  fireEvent.change(screen.getByLabelText("Connection ID"), { target: { value: "conn-new" } });
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  // the error toast comes after the rejected reply, so an export that still followed would already be sent
  await waitFor(() => expect(toast.fromError).toHaveBeenCalledTimes(1));
  expect(calls(sent)).toEqual(["GET /cloudzero/settings", "POST /cloudzero/init"]);
  expect(screen.getByLabelText("CloudZero API Key")).toBeInTheDocument();
});

it("cloudzeroEmptySettingsInit: a failed settings read keeps the form for a first /cloudzero/init", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    path === "/cloudzero/settings"
      ? jsonReply({ detail: "database unavailable" }, 500)
      : jsonReply({ message: "ok", status: "success" }),
  );
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  fireEvent.change(await screen.findByLabelText("CloudZero API Key"), { target: { value: "cz-key-123456789" } });
  await waitFor(() =>
    expect(toast.fromError).toHaveBeenCalledWith(expect.stringContaining("Failed to load existing settings")),
  );
  fireEvent.change(screen.getByLabelText("Connection ID"), { target: { value: "conn-new" } });
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  await waitFor(() =>
    expect(calls(sent)).toEqual(["GET /cloudzero/settings", "POST /cloudzero/init", "POST /cloudzero/export"]),
  );
});

it("cloudzeroEmptySettingsInit: settings with a connection id count as configured and skip the save", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    path === "/cloudzero/settings"
      ? jsonReply({ ...UNCONFIGURED, connection_id: "conn-live", status: "configured" })
      : jsonReply({ message: "exported", status: "success" }),
  );
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  await screen.findByText(/conn-live/);
  expect(screen.queryByLabelText("CloudZero API Key")).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  await waitFor(() => expect(calls(sent)).toEqual(["GET /cloudzero/settings", "POST /cloudzero/export"]));
});
