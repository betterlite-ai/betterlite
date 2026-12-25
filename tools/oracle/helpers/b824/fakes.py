import logging
import sys
import types
from collections.abc import Awaitable, Callable
from logging import Logger
from types import TracebackType
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, TypeVar, overload

from fastapi import FastAPI, Request
from litellm.proxy._types import LitellmUserRoles, ReconcileOutcome, UserAPIKeyAuth
from litellm.proxy.management_endpoints.model_access_group_management_endpoints import (
    router,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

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


NameFilter = TypedDict("NameFilter", {"in": list[str]})


class ModelNameWhere(TypedDict):
    model_name: NameFilter


class ModelIdWhere(TypedDict):
    model_id: str


class ModelInfoData(TypedDict):
    model_info: str


class BudgetWhere(TypedDict):
    access_group_name: str


class AuthCache(Protocol):
    async def async_delete_cache(self, *, key: str) -> None: ...


class NamedModels(Protocol):
    def get_model_names(self) -> list[str]: ...


class Deployment:
    def __init__(self, fields: DeploymentFields) -> None:
        self.model_id: str = fields["model_id"]
        self.model_name: str = fields["model_name"]
        self.model_info: JsonValue = fields["model_info"]


class Link:
    def __init__(self, access_group_name: str) -> None:
        self.access_group_name: str = access_group_name


class ModelTable:
    def __init__(self, call: CallFields, operations: list[str]) -> None:
        self.deployments: list[Deployment] = [
            Deployment(fields) for fields in call["deployments"]
        ]
        self.hidden: set[str] = set(call["hide_from_first_read"])
        self.operations: list[str] = operations
        self.reads = 0

    async def find_many(self, *, where: ModelNameWhere | None = None) -> list[Deployment]:
        if where is None:
            self.operations.append("deployments_read")
            self.reads += 1
            if self.reads == 1:
                return [
                    deployment
                    for deployment in self.deployments
                    if deployment.model_id not in self.hidden
                ]
            return list(self.deployments)
        names = where["model_name"]["in"]
        self.operations.append("deployments_read_names:" + ",".join(names))
        return [
            deployment
            for deployment in self.deployments
            if deployment.model_name in names
        ]

    async def find_unique(self, *, where: ModelIdWhere) -> Deployment | None:
        model_id = where["model_id"]
        self.operations.append("deployment_read:" + model_id)
        for deployment in self.deployments:
            if deployment.model_id == model_id:
                return deployment
        return None

    async def update(self, *, where: ModelIdWhere, data: ModelInfoData) -> None:
        model_id = where["model_id"]
        self.operations.append("deployment_write:" + model_id)
        for deployment in self.deployments:
            if deployment.model_id == model_id:
                deployment.model_info = BODY.validate_json(data["model_info"])
                return


class BudgetTable:
    def __init__(self, call: CallFields, operations: list[str]) -> None:
        self.links: list[Link] = [Link(name) for name in call["budget_rows"]]
        self.operations: list[str] = operations

    async def delete(self, *, where: BudgetWhere) -> Link | None:
        access_group = where["access_group_name"]
        self.operations.append("budget_delete:" + access_group)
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


class Caller(AuthCache):
    def __init__(self, operations: list[str]) -> None:
        self.user_id = "oracle"
        self.user_role = LitellmUserRoles.PROXY_ADMIN
        self.operations: list[str] = operations

    @override
    async def async_delete_cache(self, *, key: str) -> None:
        self.operations.append("evict:" + key)


class FakeRouter(NamedModels):
    def __init__(
        self, names: list[str], live_before: list[str], operations: list[str]
    ) -> None:
        self.names: list[str] = names
        self.live_before: list[str] = live_before
        self.operations: list[str] = operations
        self.model_list: list[dict[str, JsonValue]] = []
        self.auto_routers: dict[str, JsonValue] = {}
        self.complexity_routers: dict[str, JsonValue] = {}
        self.adaptive_routers: dict[str, JsonValue] = {}
        self.quality_routers: dict[str, JsonValue] = {}

    @override
    def get_model_names(self) -> list[str]:
        return list(self.names)

    def get_model_ids(self) -> list[str]:
        self.operations.append("snapshot")
        return list(self.live_before)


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


class FakeProxyConfig:
    def __init__(self, operations: list[str]) -> None:
        self.operations: list[str] = operations

    async def _add_deployment_locked(
        self, *, prisma_client: FakePrisma, proxy_logging_obj: None
    ) -> ReconcileOutcome:
        del prisma_client, proxy_logging_obj
        self.operations.append("clear_cache")
        return PROXY.outcome


class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.llm_router: FakeRouter | None = None
        self.user_api_key_cache: Caller | None = None
        self.redis_usage_cache: None = None
        self.MODEL_RECONCILE_LOCK: ReconcileLock = ReconcileLock()
        self.proxy_config: FakeProxyConfig = FakeProxyConfig([])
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
