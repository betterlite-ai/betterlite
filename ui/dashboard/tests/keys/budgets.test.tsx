import { ModelMaxBudgetEditor } from "@/components/key_team_helpers/ModelMaxBudgetEditor";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { chooseSelectOption, fireEvent, renderWithProviders, screen } from "../test-utils";

it("edits and clears model caps without a subscription while preserving the stored rate limit", async () => {
  const change = vi.fn();
  const user = userEvent.setup();
  renderWithProviders(
    <ModelMaxBudgetEditor
      premiumUser={false}
      availableModels={["gpt-4o", "gpt-4o-mini"]}
      value={{ "gpt-4o": { budget_limit: 5, time_period: "7d", rpm_limit: 6 } }}
      usage={{ "gpt-4o": { budget_limit: 5, time_period: "7d", current_spend: 2 } }}
      onChange={change}
    />,
  );
  expect(screen.getByText("Current window spend: $2 of $5")).toBeInTheDocument();
  const cap = screen.getByPlaceholderText("Max spend ($)");
  expect(cap).toBeEnabled();
  expect(cap).toHaveAttribute("min", "0");
  expect(cap).toHaveAttribute("step", "any");
  fireEvent.change(cap, { target: { value: "0" } });
  expect(change).toHaveBeenLastCalledWith({ "gpt-4o": { budget_limit: 0, time_period: "7d", rpm_limit: 6 } });
  await user.click(screen.getByRole("button", { name: "Remove model budget" }));
  expect(change).toHaveBeenLastCalledWith({});

  await user.click(screen.getByRole("button", { name: "Add Model Budget" }));
  await chooseSelectOption(user, screen.getByPlaceholderText("Select model"), "gpt-4o-mini");
  expect(change).toHaveBeenLastCalledWith({});
  fireEvent.change(screen.getByPlaceholderText("Max spend ($)"), { target: { value: "0.001" } });
  expect(change).toHaveBeenLastCalledWith({ "gpt-4o-mini": { budget_limit: 0.001, time_period: "30d" } });
  await chooseSelectOption(user, screen.getByText("Monthly"), "Hourly");
  expect(change).toHaveBeenLastCalledWith({ "gpt-4o-mini": { budget_limit: 0.001, time_period: "1h" } });
});
