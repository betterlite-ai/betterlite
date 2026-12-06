from typing import Literal, TypedDict


class Caller(TypedDict):
    user_id: str | None


class DeploymentInput(TypedDict):
    model_id: str
    model_name: str
    access_groups: list[str]


class BudgetInput(TypedDict):
    budget_id: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: str | None


class LinkInput(TypedDict):
    access_group_name: str
    spend: float
    budget_id: str | None
    created_by: str | None
    updated_by: str | None


class DatabaseInput(TypedDict):
    deployments: list[DeploymentInput]
    budgets: list[BudgetInput]
    links: list[LinkInput]


class Call(TypedDict):
    method: Literal["get", "put", "delete"]
    access_group: str
    body: str | None
    authenticated: bool
    database: DatabaseInput | None
    caller: Caller


class Input(TypedDict):
    calls: list[Call]
