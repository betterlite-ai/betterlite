import userEvent from "@testing-library/user-event";
import { fireEvent, renderWithProviders, screen, waitFor } from "../test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/components/ModelSelect/ModelSelect", () => ({
  ModelSelect: ({ onChange }: { onChange: (values: string[]) => void }) => (
    <button type="button" onClick={() => onChange(["gpt-5.2"])}>
      set-models
    </button>
  ),
}));

vi.mock("@/components/vector_store_management/VectorStoreSelector", () => ({
  __esModule: true,
  default: ({ onChange }: { onChange: (values: string[]) => void }) => (
    <button type="button" onClick={() => onChange(["vs-1"])}>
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
    <button type="button" onClick={() => onChange({ servers: ["srv-1"], accessGroups: [], toolsets: ["ts-1"] })}>
      set-mcp
    </button>
  ),
}));

import { OrgCreateDialog } from "@/components/organization/org-create/OrgCreateDialog";

interface CapturedRequest {
  url: URL;
  method: string;
  body: string;
}

const requests: CapturedRequest[] = [];
const fetchMock = vi.fn();

const responseBody = (body: unknown): Response =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

const createRequest = () => requests.find((request) => request.url.pathname === "/organization/new");

const bodyOf = (request: CapturedRequest | undefined): unknown => JSON.parse(request?.body ?? "null");

const renderDialog = () => renderWithProviders(<OrgCreateDialog open onOpenChange={vi.fn()} accessToken="sk-test" />);

beforeEach(() => {
  requests.length = 0;
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
    const request =
      input instanceof Request ? input : new Request(new URL(String(input), "http://localhost:3000"), init);
    requests.push({
      url: new URL(request.url),
      method: request.method,
      body: await request.clone().text(),
    });
    return responseBody({ organization_id: "org-1", organization_alias: "acme" });
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("OrgCreateDialog requests", () => {
  it("posts the untrimmed organization_alias with an empty model list for a minimal create", async () => {
    const user = userEvent.setup();
    renderDialog();

    await user.type(screen.getByLabelText("Organization Name"), "  Acme  ");
    await user.click(screen.getByRole("button", { name: "Create Organization" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(createRequest()?.method).toBe("POST");
    expect(bodyOf(createRequest())).toEqual({ organization_alias: "  Acme  ", models: [] });
  });

  it("posts only the budget fields that carry a value", async () => {
    const user = userEvent.setup();
    renderDialog();

    await user.type(screen.getByLabelText("Organization Name"), "acme");
    await user.type(screen.getByLabelText("Max Budget (USD)"), "0.001");
    await user.type(screen.getByLabelText("Tokens per minute Limit (TPM)"), "1000");
    await user.click(screen.getByRole("button", { name: "Create Organization" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(createRequest())).toEqual({
      organization_alias: "acme",
      models: [],
      max_budget: 0.001,
      tpm_limit: 1000,
    });
  });

  it("posts object_permission with exactly the selected grant categories", async () => {
    const user = userEvent.setup();
    renderDialog();

    await user.type(screen.getByLabelText("Organization Name"), "acme");
    await user.click(screen.getByRole("button", { name: "set-models" }));
    await user.click(screen.getByRole("button", { name: "set-vector-stores" }));
    await user.click(screen.getByRole("button", { name: "set-mcp" }));
    await user.click(screen.getByRole("button", { name: "Create Organization" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(createRequest())).toEqual({
      organization_alias: "acme",
      models: ["gpt-5.2"],
      object_permission: {
        vector_stores: ["vs-1"],
        mcp_servers: ["srv-1"],
        mcp_toolsets: ["ts-1"],
      },
    });
  });

  it("posts metadata as a JSON object", async () => {
    const user = userEvent.setup();
    renderDialog();

    await user.type(screen.getByLabelText("Organization Name"), "acme");
    fireEvent.change(screen.getByLabelText("Metadata"), { target: { value: '{"team":"core"}' } });
    await user.click(screen.getByRole("button", { name: "Create Organization" }));

    await waitFor(() => expect(requests).toHaveLength(1));
    expect(bodyOf(createRequest())).toEqual({
      organization_alias: "acme",
      models: [],
      metadata: { team: "core" },
    });
  });

  it("does not post while the metadata is not a JSON object", async () => {
    const user = userEvent.setup();
    renderDialog();

    await user.type(screen.getByLabelText("Organization Name"), "acme");
    fireEvent.change(screen.getByLabelText("Metadata"), { target: { value: "not json" } });
    await user.click(screen.getByRole("button", { name: "Create Organization" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("Metadata must be a valid JSON object");
    expect(requests).toHaveLength(0);
  });
});
