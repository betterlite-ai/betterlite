import CloudZeroExportModal from "@/components/cloudzero_export_modal";
import { toast } from "@/lib/toast";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "../test-utils";
import {
  DISCOVERED_AUTH as AUTH,
  discoverGatewayBase,
  forgetGatewayBase,
  GATEWAY,
  jsonReply,
  stubFetch,
} from "./costFetch";

const CONFIGURED = {
  api_key_masked: "cz-1****4567",
  connection_id: "conn-live",
  timezone: "UTC",
  status: "configured",
};

beforeEach(discoverGatewayBase);
afterEach(() => {
  forgetGatewayBase();
  vi.clearAllMocks();
});

it("cloudzeroModalUsesDiscoveredBase: a failed export under the discovered base keeps the modal open", async () => {
  const user = userEvent.setup();
  const onClose = vi.fn();
  const sent = stubFetch(({ path }) =>
    path.endsWith("/cloudzero/settings") ? jsonReply(CONFIGURED) : jsonReply({ detail: "export failed" }, 500),
  );
  render(<CloudZeroExportModal isOpen onClose={onClose} accessToken="sk-cost-admin" />);

  await screen.findByText(/conn-live/);
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  await waitFor(() => expect(toast.fromError).toHaveBeenCalledTimes(1));
  expect(sent.map(({ origin, path }) => `${origin}${path}`)).toEqual([
    `${GATEWAY}/litellm/cloudzero/settings`,
    `${GATEWAY}/litellm/cloudzero/export`,
  ]);
  expect(onClose).not.toHaveBeenCalled();
  expect(toast.success).not.toHaveBeenCalled();
});

it("cloudzeroModalUsesDiscoveredBase: settings and export go to the discovered base with the custom auth header", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    path.endsWith("/cloudzero/settings")
      ? jsonReply(CONFIGURED)
      : jsonReply({ message: "exported", status: "success" }),
  );
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  await screen.findByText(/conn-live/);
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  await waitFor(() => expect(sent).toHaveLength(2));
  expect(sent).toEqual([
    {
      method: "GET",
      origin: "https://gateway.example",
      path: "/litellm/cloudzero/settings",
      headers: AUTH,
      body: null,
    },
    {
      method: "POST",
      origin: "https://gateway.example",
      path: "/litellm/cloudzero/export",
      headers: AUTH,
      body: { limit: 100000, operation: "replace_hourly" },
    },
  ]);
});

it("cloudzeroModalUsesDiscoveredBase: a first save posts /cloudzero/init under the discovered base", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ path }) =>
    path.endsWith("/cloudzero/settings")
      ? jsonReply({ error: "CloudZero settings not found" }, 404)
      : jsonReply({ message: "ok", status: "success" }),
  );
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  fireEvent.change(await screen.findByLabelText("CloudZero API Key"), { target: { value: "cz-key-123456789" } });
  fireEvent.change(screen.getByLabelText("Connection ID"), { target: { value: "conn-new" } });
  await user.click(screen.getByRole("button", { name: "Export to CloudZero" }));

  await waitFor(() => expect(sent).toHaveLength(3));
  expect(sent.slice(1)).toEqual([
    {
      method: "POST",
      origin: "https://gateway.example",
      path: "/litellm/cloudzero/init",
      headers: AUTH,
      body: { api_key: "cz-key-123456789", connection_id: "conn-new", timezone: "UTC" },
    },
    {
      method: "POST",
      origin: "https://gateway.example",
      path: "/litellm/cloudzero/export",
      headers: AUTH,
      body: { limit: 100000, operation: "replace_hourly" },
    },
  ]);
});

it("cloudzeroModalUsesDiscoveredBase: the CloudZero logo resolves under the discovered root path", async () => {
  const user = userEvent.setup();
  stubFetch(() => jsonReply(CONFIGURED));
  render(<CloudZeroExportModal isOpen onClose={vi.fn()} accessToken="sk-cost-admin" />);

  await screen.findByText(/conn-live/);
  await user.click(screen.getByRole("combobox"));

  const logos = await screen.findAllByAltText("CloudZero");
  for (const logo of logos) {
    expect(logo).toHaveAttribute("src", "/litellm/cloudzero.png");
  }
});
