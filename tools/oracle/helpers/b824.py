import logging
import sys
import types
from collections.abc import Awaitable, Callable
from logging import Logger
from types import TracebackType
from typing import Final, Literal, TypeAlias, TypedDict, TypeVar, overload

from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, ReconcileOutcome, UserAPIKeyAuth
from litellm.proxy.management_endpoints.model_access_group_management_endpoints import (
    router,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

CREATE_PATH: Final = "/access_group/new"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], "Caller"]
_Default = TypeVar("_Default")


class DeploymentFields(TypedDict):
    model_id: str
    model_name: str
    model_info: JsonValue


class CallFields(TypedDict):
    function: Literal["create", "update", "delete"]
    access_group: str
    model_names: list[str] | None
    model_ids: list[str] | None
    database: bool
    deployments: list[DeploymentFields]
    hide_from_first_read: list[str]
    budget_rows: list[str]
    budgets: list[str]
    router_model_names: list[str] | None
    live_before: list[str]
    reload_still_desired: list[str] | None
    reload_live_after: list[str] | None


class Input(TypedDict):
    calls: list[CallFields]


class NewBody(TypedDict):
    access_group: str
    model_names: list[str] | None
    model_ids: list[str] | None


class UpdateBody(TypedDict):
    model_names: list[str] | None
    model_ids: list[str] | None


NameFilter = TypedDict("NameFilter", {"in": list[str]})


class ModelNameWhere(TypedDict):
    model_name: NameFilter


class ModelIdWhere(TypedDict):
    model_id: str


class ModelInfoData(TypedDict):
    model_info: str


class BudgetWhere(TypedDict):
    access_group_name: str


class DeploymentEffect(TypedDict):
    model_id: str
    model_name: str
    model_info: JsonValue


class Effects(TypedDict):
    deployments: list[DeploymentEffect]
    budget_groups: list[str]
    budgets: list[str]
    operations: list[str]


class Answer(TypedDict):
    status: int
    body: JsonValue
    effects: Effects


class Operations:
    def __init__(self) -> None:
        self.entries: list[str] = []

    def record(self, operation: str) -> None:
        self.entries.append(operation)


class Deployment:
    def __init__(self, fields: DeploymentFields) -> None:
        self.model_id: str = fields["model_id"]
        self.model_name: str = fields["model_name"]
        self.model_info: JsonValue = fields["model_info"]


class Link:
    def __init__(self, access_group_name: str) -> None:
        self.access_group_name: str = access_group_name


class ModelTable:
    def __init__(self, call: CallFields, operations: Operations) -> None:
        self.deployments: list[Deployment] = [
            Deployment(fields) for fields in call["deployments"]
        ]
        self.hidden: set[str] = set(call["hide_from_first_read"])
        self.operations: Operations = operations
        self.reads = 0

    async def find_many(self, *, where: ModelNameWhere | None = None) -> list[Deployment]:
        if where is None:
            self.operations.record("deployments_read")
            self.reads += 1
            if self.reads == 1:
                return [
                    deployment
                    for deployment in self.deployments
                    if deployment.model_id not in self.hidden
                ]
            return list(self.deployments)
        names = where["model_name"]["in"]
        self.operations.record("deployments_read_names:" + ",".join(names))
        return [
            deployment
            for deployment in self.deployments
            if deployment.model_name in names
        ]

    async def find_unique(self, *, where: ModelIdWhere) -> Deployment | None:
        model_id = where["model_id"]
        self.operations.record("deployment_read:" + model_id)
        for deployment in self.deployments:
            if deployment.model_id == model_id:
                return deployment
        return None

    async def update(self, *, where: ModelIdWhere, data: ModelInfoData) -> None:
        model_id = where["model_id"]
        self.operations.record("deployment_write:" + model_id)
        for deployment in self.deployments:
            if deployment.model_id == model_id:
                deployment.model_info = BODY.validate_json(data["model_info"])
                return


class BudgetTable:
    def __init__(self, call: CallFields, operations: Operations) -> None:
        self.links: list[Link] = [Link(name) for name in call["budget_rows"]]
        self.operations: Operations = operations

    async def delete(self, *, where: BudgetWhere) -> Link | None:
        access_group = where["access_group_name"]
        self.operations.record("budget_delete:" + access_group)
        for index, link in enumerate(self.links):
            if link.access_group_name == access_group:
                return self.links.pop(index)
        return None


class FakeDb:
    def __init__(self, model_table: ModelTable, budget_table: BudgetTable) -> None:
        self.litellm_proxymodeltable: ModelTable = model_table
        self.litellm_modelaccessgroupbudgettable: BudgetTable = budget_table


class FakePrisma:
    def __init__(self, model_table: ModelTable, budget_table: BudgetTable) -> None:
        self.db = FakeDb(model_table, budget_table)


class Caller:
    def __init__(self, operations: Operations) -> None:
        self.user_id = "oracle"
        self.user_role = LitellmUserRoles.PROXY_ADMIN
        self.operations: Operations = operations

    async def async_delete_cache(self, *, key: str) -> None:
        self.operations.record("evict:" + key)


class FakeRouter:
    def __init__(
        self, names: list[str], live_before: list[str], operations: Operations
    ) -> None:
        self.names: list[str] = names
        self.live_before: list[str] = live_before
        self.operations: Operations = operations
        self.model_list: list[dict[str, JsonValue]] = []
        self.auto_routers: dict[str, JsonValue] = {}
        self.complexity_routers: dict[str, JsonValue] = {}
        self.adaptive_routers: dict[str, JsonValue] = {}
        self.quality_routers: dict[str, JsonValue] = {}

    def get_model_names(self) -> list[str]:
        return list(self.names)

    def get_model_ids(self) -> list[str]:
        self.operations.record("snapshot")
        return list(self.live_before)

    def delete_deployment(self, model_id: str) -> None:
        del model_id
        return None


class ReconcileLock:
    async def __aenter__(self) -> None:
        return None

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        del exc_type, exc, traceback
        return None


class FakeProxyConfig:
    def __init__(self, operations: Operations) -> None:
        self.operations: Operations = operations

    async def _add_deployment_locked(
        self, *, prisma_client: FakePrisma, proxy_logging_obj: None
    ) -> ReconcileOutcome:
        del prisma_client, proxy_logging_obj
        self.operations.record("clear_cache")
        return PROXY.outcome


class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.llm_router: FakeRouter | None = None
        self.user_api_key_cache: Caller | None = None
        self.redis_usage_cache: None = None
        self.MODEL_RECONCILE_LOCK: ReconcileLock = ReconcileLock()
        self.proxy_config: FakeProxyConfig = FakeProxyConfig(Operations())
        self.proxy_logging_obj: None = None
        self.verbose_proxy_logger: Logger = logging.getLogger("LiteLLM")
        self.store_model_in_db: bool = False
        self.outcome: ReconcileOutcome = ReconcileOutcome(None, None)


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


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


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: Caller) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(router)

    def auth(self) -> Caller:
        return self.caller


def update_path(access_group: str) -> str:
    return f"/access_group/{access_group}/update"


def delete_path(access_group: str) -> str:
    return f"/access_group/{access_group}/delete"


def outcome_for(call: CallFields) -> ReconcileOutcome:
    still = call["reload_still_desired"]
    after = call["reload_live_after"]
    desired = None if still is None else frozenset(still)
    live = None if after is None else frozenset(after)
    return ReconcileOutcome(desired, live)


def effects_of(
    model_table: ModelTable, budget_table: BudgetTable, budgets: list[str]
) -> Effects:
    deployments: list[DeploymentEffect] = [
        DeploymentEffect(
            model_id=deployment.model_id,
            model_name=deployment.model_name,
            model_info=deployment.model_info,
        )
        for deployment in model_table.deployments
    ]
    groups = [link.access_group_name for link in budget_table.links]
    return Effects(
        deployments=deployments,
        budget_groups=groups,
        budgets=budgets,
        operations=model_table.operations.entries,
    )


def answer_for(call: CallFields) -> Answer:
    operations = Operations()
    model_table = ModelTable(call, operations)
    budget_table = BudgetTable(call, operations)
    caller = Caller(operations)
    PROXY.prisma_client = (
        FakePrisma(model_table, budget_table) if call["database"] else None
    )
    names = call["router_model_names"]
    PROXY.llm_router = (
        None if names is None else FakeRouter(names, call["live_before"], operations)
    )
    PROXY.user_api_key_cache = caller
    PROXY.proxy_config = FakeProxyConfig(operations)
    PROXY.outcome = outcome_for(call)
    client = TestClient(App(caller), raise_server_exceptions=False)
    if call["function"] == "create":
        body = NewBody(
            access_group=call["access_group"],
            model_names=call["model_names"],
            model_ids=call["model_ids"],
        )
        response = client.post(CREATE_PATH, json=body)
    elif call["function"] == "update":
        update_body = UpdateBody(
            model_names=call["model_names"], model_ids=call["model_ids"]
        )
        response = client.put(update_path(call["access_group"]), json=update_body)
    else:
        response = client.delete(delete_path(call["access_group"]))
    return Answer(
        status=response.status_code,
        body=BODY.validate_json(response.content),
        effects=effects_of(model_table, budget_table, call["budgets"]),
    )


def run(input_value: Input) -> list[Answer]:
    return [answer_for(call) for call in input_value["calls"]]
