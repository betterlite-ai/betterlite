import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { projectKeys } from "@/app/(dashboard)/hooks/projects/useProjects";
import { ProjectsPage } from "@/app/(dashboard)/projects/_components/ProjectsPage";
import { renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";

const reads = [
  { page: "list", searchParams: "", path: "/project/list", key: projectKeys.list({}) },
  {
    page: "details",
    searchParams: "?project=qa%20%2F%26",
    path: "/project/info?project_id=qa%20%2F%26",
    key: projectKeys.detail("qa /&"),
  },
];

const unavailable = "Project management is unavailable in this build";
const requests: Request[] = [];

function respond(status: number, detail: string) {
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push(new Request(input, init));
    return Response.json({ detail }, { status });
  });
}

beforeEach(() => {
  requests.length = 0;
  testQueryClient.clear();
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe.each(reads)("Project $page", ({ searchParams, path, key }) => {
  it("explains a missing route without mounting team, key or write controls", async () => {
    respond(404, "Not Found");
    renderWithProviders(<ProjectsPage />, { searchParams });

    expect(await screen.findByText(unavailable)).toBeInTheDocument();
    expect(testQueryClient.getQueryState(key)?.error).toMatchObject({ status: 404 });
    expect(testQueryClient.getQueryData(key)).toBeUndefined();
    expect(screen.queryByRole("button", { name: /create project|edit project|retry/i })).not.toBeInTheDocument();
    expect(screen.queryByText("No projects yet")).not.toBeInTheDocument();
    expect(screen.queryByText("Project not found")).not.toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Teams" })).toHaveAttribute("href", "/ui/teams");
    expect(requests).toHaveLength(1);
    expect(requests[0].url).toBe(window.location.origin + path);
    expect(requests[0].method).toBe("GET");
    expect(requests[0].body).toBeNull();
    expect(requests[0].headers.get("Authorization")).toBe("Bearer 123");
    expect(requests[0].headers.get("Content-Type")).toBe("application/json");
  });

  it("preserves status when a transient error has no JSON body", async () => {
    vi.stubGlobal("fetch", async () => new Response(null, { status: 502 }));
    renderWithProviders(<ProjectsPage />, { searchParams });
    expect(await screen.findByRole("alert")).toHaveTextContent("HTTP 502");
    expect(testQueryClient.getQueryState(key)?.error).toMatchObject({ status: 502 });
    expect(screen.getByRole("button", { name: "Retry" })).toBeEnabled();
  });

  it.each([
    [401, "Please sign in"],
    [403, "Permission denied"],
    [500, "Service error"],
  ] as const)("keeps HTTP %i distinct and retries the same lookup", async (status, message) => {
    const user = userEvent.setup();
    respond(status, message);
    renderWithProviders(<ProjectsPage />, { searchParams });

    expect(await screen.findByRole("alert")).toHaveTextContent(message);
    expect(testQueryClient.getQueryState(key)?.error).toMatchObject({ status });
    expect(screen.queryByText(unavailable)).not.toBeInTheDocument();
    respond(404, "Not Found");
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText(unavailable)).toBeInTheDocument();
    expect(requests.map((request) => request.url)).toEqual([
      window.location.origin + path,
      window.location.origin + path,
    ]);
  });
});

it("checks a cached project before loading its team or keys and keeps Back usable", async () => {
  const user = userEvent.setup();
  testQueryClient.setQueryDefaults(projectKeys.all, { staleTime: 0, refetchOnMount: true });
  testQueryClient.setQueryData(projectKeys.list({}), [{ project_id: "old", team_id: "eng" }]);
  respond(404, "Not Found");
  renderWithProviders(<ProjectsPage />, { searchParams: "?project=old" });

  expect(await screen.findByText(unavailable)).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Edit Project" })).not.toBeInTheDocument();
  expect(screen.queryByPlaceholderText("Filter by key name...")).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Back" }));
  await waitFor(() => expect(testQueryClient.getQueryState(projectKeys.list({}))?.status).toBe("error"));
  expect(await screen.findByText(unavailable)).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Create Project" })).not.toBeInTheDocument();
  expect(requests.map((request) => new URL(request.url).pathname)).toEqual(["/project/info", "/project/list"]);
});
