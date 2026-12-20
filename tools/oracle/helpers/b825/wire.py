from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Literal, NotRequired, TypeAlias, TypedDict

from fastapi import Request
from litellm.proxy._types import UserAPIKeyAuth
from pydantic import JsonValue

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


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


class BudgetCreateEffect(TypedDict):
    kind: Literal["budget_create"]
    budget_id: str
    created_by: str
    updated_by: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None


class BudgetUpdateEffect(TypedDict):
    kind: Literal["budget_update"]
    budget_id: str
    updated_by: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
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
