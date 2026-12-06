from dataclasses import dataclass
from datetime import datetime
from typing import Literal, TypedDict

from pydantic import JsonValue
from typing_extensions import NotRequired


@dataclass
class DeploymentRow:
    model_id: str
    model_name: str
    model_info: dict[str, JsonValue]


@dataclass
class BudgetRow:
    budget_id: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: str | None


@dataclass
class LinkRow:
    access_group_name: str
    spend: float
    budget_id: str | None
    created_by: str | None
    updated_by: str | None
    litellm_budget_table: BudgetRow | None


class BudgetFields(TypedDict):
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None


class BudgetCreateEffect(BudgetFields):
    kind: Literal["budget_create"]
    budget_id: str
    created_by: str
    updated_by: str


class BudgetUpdateEffect(BudgetFields):
    kind: Literal["budget_update"]
    budget_id: str
    updated_by: str
    budget_reset_at: str | None


class LinkUpsertEffect(TypedDict):
    kind: Literal["link_upsert"]
    access_group_name: str
    create_budget_id: str | None
    create_created_by: str
    create_updated_by: str
    update_budget_id: str | None
    update_updated_by: str


class LinkDeleteEffect(TypedDict):
    kind: Literal["link_delete"]
    access_group_name: str


Effect = BudgetCreateEffect | BudgetUpdateEffect | LinkUpsertEffect | LinkDeleteEffect


class BudgetState(TypedDict):
    budget_id: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: NotRequired[str]


class LinkState(TypedDict):
    access_group_name: str
    spend: float
    budget_id: str | None
    created_by: str | None
    updated_by: str | None


class State(TypedDict):
    budgets: list[BudgetState]
    links: list[LinkState]


class Answer(TypedDict):
    status: int
    body: JsonValue
    effects: list[Effect]
    state: State


class BudgetCreateData(TypedDict):
    max_budget: NotRequired[float]
    soft_budget: NotRequired[float]
    budget_duration: NotRequired[str]
    created_by: str
    updated_by: str


class BudgetUpdateData(TypedDict):
    budget_id: str
    updated_by: str
    max_budget: NotRequired[float]
    soft_budget: NotRequired[float]
    budget_duration: NotRequired[str]
    budget_reset_at: NotRequired[datetime]


class LinkCreateData(TypedDict):
    access_group_name: str
    budget_id: str | None
    created_by: str
    updated_by: str


class LinkUpdateData(TypedDict):
    budget_id: str | None
    updated_by: str


class LinkUpsertData(TypedDict):
    create: LinkCreateData
    update: LinkUpdateData
