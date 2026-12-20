import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, Literal, TypeAlias, TypedDict, TypeVar, overload

from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints.model_access_group_management_endpoints import router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

LIST_PATH: Final = "/access_group/list"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class DeploymentFields(TypedDict):
    model_name: str
    access_groups: list[str] | None


class BudgetFields(TypedDict):
    budget_id: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: str | None


class LinkFields(TypedDict):
    access_group_name: str
    spend: float
    budget_id: str | None
    budget: BudgetFields | None


class CallFields(TypedDict):
    function: Literal["list", "info"]
    access_group: str | None
    database: bool
    deployments: list[DeploymentFields]
    budget_rows: list[LinkFields]


class Input(TypedDict):
    calls: list[CallFields]


class Answer(TypedDict):
    status: int
    body: JsonValue


# a LiteLLM_ProxyModelTable row as the discovery walk reads it
class Deployment:
    def __init__(self, fields: DeploymentFields) -> None:
        groups = fields["access_groups"]
        self.model_name: str = fields["model_name"]
        self.model_info: dict[str, list[str]] | None = (
            None if groups is None else {"access_groups": groups}
        )


# a LiteLLM_BudgetTable row joined into a link row
class Budget:
    def __init__(self, fields: BudgetFields) -> None:
        self.budget_id: str = fields["budget_id"]
        self.max_budget: float | None = fields["max_budget"]
        self.soft_budget: float | None = fields["soft_budget"]
        self.budget_duration: str | None = fields["budget_duration"]
        self.budget_reset_at: str | None = fields["budget_reset_at"]


# a LiteLLM_ModelAccessGroupBudgetTable row plus its litellm_budget_table relation
class Link:
    def __init__(self, fields: LinkFields) -> None:
        budget = fields["budget"]
        self.access_group_name: str = fields["access_group_name"]
        self.spend: float = fields["spend"]
        self.budget_id: str | None = fields["budget_id"]
        self.litellm_budget_table: Budget | None = None if budget is None else Budget(budget)


class ModelTable:
    def __init__(self, deployments: list[Deployment]) -> None:
        self.deployments = deployments

    async def find_many(self, **_options: JsonValue) -> list[Deployment]:
        del _options
        return self.deployments


class BudgetTable:
    def __init__(self, budget_rows: list[Link]) -> None:
        self.budget_rows = budget_rows

    async def find_many(self, *, include: dict[str, bool]) -> list[Link]:
        del include
        return self.budget_rows

    async def find_unique(self, *, where: dict[str, str], include: dict[str, bool]) -> Link | None:
        del include
        for row in self.budget_rows:
            if row.access_group_name == where["access_group_name"]:
                return row
        return None


class FakeDb:
    def __init__(self, deployments: list[Deployment], budget_rows: list[Link]) -> None:
        self.litellm_proxymodeltable = ModelTable(deployments)
        self.litellm_modelaccessgroupbudgettable = BudgetTable(budget_rows)


class FakePrisma:
    def __init__(self, deployments: list[Deployment], budget_rows: list[Link]) -> None:
        self.db = FakeDb(deployments, budget_rows)


# the proxy module both endpoints read their database from
class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


# the lookup FastAPI makes for the key check, answered for every callback the routes declare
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


# the management routes with the call's caller in place of the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def info_url(access_group: str | None) -> str:
    if access_group is None:
        raise ValueError("an info call needs an access_group")
    return f"/access_group/{access_group}/info"


def ask(caller: UserAPIKeyAuth, url: str) -> Answer:
    client = TestClient(App(caller), raise_server_exceptions=False)
    response = client.get(url)
    return {"status": response.status_code, "body": BODY.validate_json(response.content)}


def answer_for(call: CallFields) -> Answer:
    PROXY.prisma_client = (
        None
        if not call["database"]
        else FakePrisma(
            [Deployment(fields) for fields in call["deployments"]],
            [Link(fields) for fields in call["budget_rows"]],
        )
    )
    caller = UserAPIKeyAuth(user_id="oracle", user_role=LitellmUserRoles.PROXY_ADMIN)
    if call["function"] == "list":
        return ask(caller, LIST_PATH)
    return ask(caller, info_url(call["access_group"]))


def run(input_value: Input) -> list[Answer]:
    return [
        answer_for(call) for call in input_value["calls"]
    ]
