import PromptCompressionTab from "@/app/(dashboard)/cost-optimization/_components/PromptCompressionTab";
import { getGuardrailsList } from "@/components/networking";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "../test-utils";
import { jsonReply, stubFetch, type SentRequest } from "./costFetch";

const HEADROOM = {
  guardrail_id: "gr-headroom",
  guardrail_name: "headroom-ui",
  litellm_params: {
    guardrail: "headroom",
    mode: "pre_call",
    api_base: "http://127.0.0.1:9/headroom",
    default_on: true,
  },
};
const LISTED = { guardrails: [HEADROOM] };

const calls = (sent: SentRequest[]) => sent.map(({ method, path }) => `${method} ${path}`);

afterEach(() => {
  vi.unstubAllGlobals();
});

it.each([
  ["a 404", () => jsonReply({ detail: "Not Found" }, 404)],
  ["a 500", () => jsonReply({ error: { message: "boom" } }, 500)],
  ["a 200 with a body that is not JSON", () => new Response("<html>proxy page</html>", { status: 200 })],
])("compressionFallsBackAfterV2Failure: %s from /v2/guardrails/list falls back to /guardrails/list", async (_, v2) => {
  const sent = stubFetch(({ path }) => (path === "/v2/guardrails/list" ? v2() : jsonReply(LISTED)));

  await expect(getGuardrailsList("sk-cost-admin")).resolves.toEqual(LISTED);

  expect(calls(sent)).toEqual(["GET /v2/guardrails/list", "GET /guardrails/list"]);
  expect(sent[1].headers).toEqual({ Authorization: "Bearer sk-cost-admin", "Content-Type": "application/json" });
});

it("compressionFallsBackAfterV2Failure: a working v2 list is the only request", async () => {
  const sent = stubFetch(() => jsonReply(LISTED));

  await expect(getGuardrailsList("sk-cost-admin")).resolves.toEqual(LISTED);

  expect(calls(sent)).toEqual(["GET /v2/guardrails/list"]);
});

it("compressionFallsBackAfterV2Failure: the tab lists through the fallback, creates the trimmed guardrail and lists again", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(({ method, path }) => {
    if (path === "/v2/guardrails/list") return jsonReply({ error: "unavailable" }, 503);
    if (method === "POST") return jsonReply({ ...HEADROOM, guardrail_id: "gr-new" });
    return jsonReply(LISTED);
  });
  render(<PromptCompressionTab accessToken="sk-cost-admin" />);

  expect(await screen.findByText("headroom-ui")).toBeInTheDocument();
  expect(screen.queryByText(/Enterprise/)).not.toBeInTheDocument();
  expect(screen.queryByRole("link", { name: "here" })).not.toBeInTheDocument();

  fireEvent.change(screen.getByPlaceholderText("headroom-compression"), { target: { value: "  headroom-ui  " } });
  fireEvent.change(screen.getByPlaceholderText("https://your-headroom-endpoint"), {
    target: { value: " http://127.0.0.1:9/headroom " },
  });
  await user.click(screen.getByRole("button", { name: "Add guardrail" }));

  await waitFor(() => expect(sent).toHaveLength(5));
  expect(calls(sent)).toEqual([
    "GET /v2/guardrails/list",
    "GET /guardrails/list",
    "POST /guardrails",
    "GET /v2/guardrails/list",
    "GET /guardrails/list",
  ]);
  expect(sent[2].body).toEqual({
    guardrail: {
      guardrail_name: "headroom-ui",
      litellm_params: {
        guardrail: "headroom",
        mode: "pre_call",
        api_base: "http://127.0.0.1:9/headroom",
        default_on: true,
      },
    },
  });
});
