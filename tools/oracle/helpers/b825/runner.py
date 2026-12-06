from collections.abc import Awaitable, Callable
from datetime import UTC, datetime, tzinfo
from typing import Final, Literal, TypeAlias, TypedDict, TypeVar, overload

from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy import proxy_server
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils import timezone_utils
from litellm.proxy.management_endpoints import model_access_group_management_endpoints as endpoints
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from .tables import (
    Answer,
    BudgetRow,
    BudgetState,
    Database,
    DeploymentRow,
    Effect,
    FakePrisma,
    LinkRow,
    LinkState,
    State,
)

BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
FROZEN_NOW: Final[datetime] = datetime(2026, 5, 1, tzinfo=UTC)
JSON_HEADERS: Final[dict[str, str]] = {"content-type": "application/json"}
MASTER_KEY: Final = "sk-oracle-b825"

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Caller(TypedDict):
    user_id: str | None


class DeploymentInput(TypedDict):
    model_id: str
    model_name: str
    access_groups: list[JsonValue]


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


class FrozenClock:
    @staticmethod
    def now(tz: tzinfo | None = None) -> datetime:
        del tz
        return FROZEN_NOW


timezone_utils.datetime = FrozenClock  # type: ignore[misc,assignment]  # noqa: E501  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/timezone_utils.py#L68


class AuthGate:
    def __init__(self, caller: UserAPIKeyAuth) -> None:
        self.caller = caller

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


class Overrides(dict[AuthCheck, AuthAnswer]):
    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        self.answer = answer

    def __bool__(self) -> bool:
        return True

    @overload
    def get(self, key: AuthCheck, default: None = None, /) -> AuthAnswer | None: ...

    @overload
    def get(self, key: AuthCheck, default: AuthAnswer, /) -> AuthAnswer: ...

    @overload
    def get(self, key: AuthCheck, default: _Default, /) -> AuthAnswer | _Default: ...

    @override
    def get(self, key: AuthCheck, default: _Default | None = None, /) -> AuthAnswer | _Default:
        del key, default
        return self.answer


# the budget routes with the call's caller standing in for the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__(exception_handlers=proxy_server.app.exception_handlers)  # type: ignore[misc]  # noqa: E501  # pyright: ignore[reportAny, reportArgumentType, reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L1731
        self.dependency_overrides = Overrides(AuthGate(caller))
        self.include_router(endpoints.router)


def database_of(input_value: DatabaseInput | None) -> Database:
    budgets: dict[str, BudgetRow] = {}
    links: dict[str, LinkRow] = {}
    deployments: list[DeploymentRow] = []
    effects: list[Effect] = []
    if input_value is None:
        return Database(deployments, budgets, links, effects)
    for row in input_value["budgets"]:
        budgets[row["budget_id"]] = BudgetRow(
            row["budget_id"],
            row["max_budget"],
            row["soft_budget"],
            row["budget_duration"],
            row["budget_reset_at"],
        )
    for link in input_value["links"]:
        links[link["access_group_name"]] = LinkRow(
            link["access_group_name"],
            link["spend"],
            link["budget_id"],
            link["created_by"],
            link["updated_by"],
            None,
        )
    for deployment in input_value["deployments"]:
        groups: list[JsonValue] = list(deployment["access_groups"])
        model_info: dict[str, JsonValue] = {"access_groups": groups}
        deployments.append(
            DeploymentRow(deployment["model_id"], deployment["model_name"], model_info)
        )
    return Database(deployments, budgets, links, effects)


def state_of(database: Database) -> State:
    budgets: list[BudgetState] = []
    for budget_id in sorted(database.budgets):
        budget = database.budgets[budget_id]
        state = BudgetState(
            budget_id=budget.budget_id,
            max_budget=budget.max_budget,
            soft_budget=budget.soft_budget,
            budget_duration=budget.budget_duration,
        )
        if budget.budget_reset_at is not None:
            state["budget_reset_at"] = budget.budget_reset_at
        budgets.append(state)
    links: list[LinkState] = []
    for name in sorted(database.links):
        link = database.links[name]
        links.append(
            LinkState(
                access_group_name=link.access_group_name,
                spend=link.spend,
                budget_id=link.budget_id,
                created_by=link.created_by,
                updated_by=link.updated_by,
            )
        )
    return State(budgets=budgets, links=links)


def answer_for(call: Call) -> Answer:
    database = database_of(call["database"])
    url = f"/access_group/{call['access_group']}/budget"
    proxy_server.prisma_client = None if call["database"] is None else FakePrisma(database)
    if call["authenticated"]:
        client = TestClient(
            App(UserAPIKeyAuth(user_id=call["caller"]["user_id"])),
            raise_server_exceptions=False,
        )
    else:
        proxy_server.master_key = MASTER_KEY
        client = TestClient(proxy_server.app, raise_server_exceptions=False)
    response = client.request(call["method"].upper(), url, content=call["body"], headers=JSON_HEADERS)
    return Answer(
        status=response.status_code,
        body=BODY.validate_json(response.content),
        effects=database.effects,
        state=state_of(database),
    )


def run(input_value: Input) -> list[Answer]:
    return [answer_for(call) for call in input_value["calls"]]
