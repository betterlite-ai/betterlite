import userEvent from "@testing-library/user-event";
import { fireEvent, renderWithProviders, screen, waitFor } from "../test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/components/ModelSelect/ModelSelect", () => ({
  ModelSelect: ({ onChange }: { onChange: (values: string[]) => void }) => (
    <button type="button" onClick={() => onChange([])}>
      clear-models
    </button>
  ),
}));

vi.mock("@/components/vector_store_management/VectorStoreSelector", () => ({
  __esModule: true,
  default: ({ onChange }: { onChange: (values: string[]) => void }) => (
    <button type="button" onClick={() => onChange(["vs-2"])}>
      set-vector-stores
    </button>
  ),
}));

vi.mock("@/components/mcp_server_management/MCPServerSelector", () => ({
  __esModule: true,
  default: ({
    onChange,
  }: {
    onChange: (values: { servers: string[]; accessGroups: string[]; toolsets: string[] }) => void;
  }) => (
    <button type="button" onClick={() => onChange({ servers: ["srv-2"], accessGroups: [], toolsets: ["ts-1"] })}>
      set-mcp
    </button>
  ),
}));

import type { Organization } from "@/components/networking";
import { OrgSettingsForm } from "@/components/organization/org-settings/OrgSettingsForm";

const ORGANIZATION: Organization = {
  organization_id: "org-1",
  organization_alias: "acme",
  budget_id: "budget-1",
  metadata: { team: "core" },
  models: ["gpt-5.2"],
  spend: 0,
  model_spend: {},
  created_at: "2026-01-01T00:00:00Z",
  created_by: "admin",
  updated_at: "2026-01-01T00:00:00Z",
  updated_by: "admin",
  litellm_budget_table: { max_budget: 100, budget_duration: "30d", tpm_limit: 1000, rpm_limit: 50 },
  teams: null,
  users: null,
  members: null,
  object_permission: {
    object_permission_id: "op-1",
    mcp_servers: ["srv-1"],
    mcp_access_groups: [],
    vector_stores: ["vs-1"],
  },
};

interface CapturedRequest {
  url: URL;
  method: string;
  body: string;
}

const requests: CapturedRequest[] = [];
const fetchMock = vi.fn();

const responseBody = (body: unknown): Response =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

const recordRequest = async (input: RequestInfo | URL, init?: RequestInit) => {
  const request =
    input instanceof Request ? input : new Request(new URL(String(input), "http://localhost:3000"), init);
  requests.push({ url: new URL(request.url), method: request.method, body: await request.clone().text() });
};

const patchRequest = () => requests.find((request) => request.url.pathname === "/v2/organization/org-1");

const bodyOf = (request: CapturedRequest | undefined): unknown => JSON.parse(request?.body ?? "null");

const renderForm = (onSaved: () => void = vi.fn()) =>
  renderWithProviders(
    <OrgSettingsForm
      organizationId="org-1"
      org={ORGANIZATION}
      accessToken="token"
      onCancel={vi.fn()}
      onSaved={onSaved}
    />,
  );

const editAlias = async (user: ReturnType<typeof userEvent.setup>, value: string) => {
  const alias = screen.getByLabelText("Organization Name");
  await user.clear(alias);
  fireEvent.change(alias, { target: { value } });
};

beforeEach(() => {
  requests.length = 0;
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
    await recordRequest(input, init);
    return responseBody({});
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("OrgSettingsForm requests", () => {
  it("patches only the edited field and calls onSaved", async () => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    renderForm(onSaved);

    await editAlias(user, "acme-2");
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(patchRequest()?.method).toBe("PATCH");
    expect(bodyOf(patchRequest())).toEqual({ organization_alias: "acme-2" });
    await waitFor(() => expect(onSaved).toHaveBeenCalledTimes(1));
  });

  it("sends null when a numeric limit is cleared", async () => {
    const user = userEvent.setup();
    renderForm();

    await user.clear(screen.getByLabelText("Tokens per minute Limit (TPM)"));
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(patchRequest())).toEqual({ tpm_limit: null });
  });

  it("sends an empty list when the models selector is cleared", async () => {
    const user = userEvent.setup();
    renderForm();

    await user.click(screen.getByRole("button", { name: "clear-models" }));
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(patchRequest())).toEqual({ models: [] });
  });

  it("sends null when the metadata is cleared", async () => {
    const user = userEvent.setup();
    renderForm();

    await user.clear(screen.getByLabelText("Metadata"));
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(patchRequest())).toEqual({ metadata: null });
  });

  it("nests a vector store change in object_permission without mcp keys", async () => {
    const user = userEvent.setup();
    renderForm();

    await user.click(screen.getByRole("button", { name: "set-vector-stores" }));
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(patchRequest())).toEqual({ object_permission: { vector_stores: ["vs-2"] } });
  });

  it("nests an mcp change with the three mcp keys", async () => {
    const user = userEvent.setup();
    renderForm();

    await user.click(screen.getByRole("button", { name: "set-mcp" }));
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(patchRequest())).toEqual({
      object_permission: { mcp_servers: ["srv-2"], mcp_access_groups: [], mcp_toolsets: ["ts-1"] },
    });
  });

  it("sends nothing when the edit returns to the original value", async () => {
    const user = userEvent.setup();
    renderForm();

    await editAlias(user, "acme");

    await waitFor(() => expect(screen.getByRole("button", { name: "Save Changes" })).toBeDisabled());
    expect(requests).toHaveLength(0);
  });

  it("keeps the form open and does not report a save when the patch fails", async () => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    fetchMock.mockImplementationOnce(async (input: RequestInfo | URL, init?: RequestInit) => {
      await recordRequest(input, init);
      return new Response(JSON.stringify({ error: { message: "boom" } }), { status: 500 });
    });
    renderForm(onSaved);

    await editAlias(user, "acme-2");
    await user.click(screen.getByRole("button", { name: "Save Changes" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(onSaved).not.toHaveBeenCalled();
    expect(screen.getByLabelText("Organization Name")).toHaveValue("acme-2");
  });
});
