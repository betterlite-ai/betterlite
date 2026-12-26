import asyncio
import sys
from collections.abc import AsyncGenerator, Callable, Mapping
from contextlib import AbstractAsyncContextManager, asynccontextmanager
from dataclasses import dataclass, field
from datetime import datetime, timedelta
from types import ModuleType
from typing import Final, Literal, Protocol, TypedDict, Unpack, cast

import litellm
from fastapi import HTTPException
from litellm.proxy._types import LiteLLM_TeamTable, UserAPIKeyAuth
from litellm.proxy.auth.litellm_license import LicenseCheck
from litellm.proxy.management_endpoints import model_management_endpoints as endpoints
from litellm.proxy.management_helpers.auto_router_permissions import MemberAutoRouterWrite
from litellm.types.management_endpoints.auto_router_endpoints import (
    RequestComplexityRouterConfig,
)
from pydantic import BaseModel, JsonValue, TypeAdapter

LOCK_KEY: Final = 5_872_301

Scenario = Literal[
    "success", "plain", "missing_team", "missing_catalog", "team_denied",
    "dependency_denied", "create_conflict", "update", "stale", "foreign_owner",
    "foreign_team", "missing_row", "write_failure", "concurrent",
]


class Row(BaseModel):
    model_id: str = "router-1"
    model_name: str = "router"
    litellm_params: dict[str, JsonValue] = {"model": "auto_router"}
    model_info: dict[str, JsonValue] = {"id": "router-1", "team_id": "team"}
    created_by: str = "actor"
    updated_at: datetime | None = None


class Team(BaseModel):
    team_id: str = "team"


@dataclass
class Table:
    scenario: Scenario
    events: list[str]
    rows: list[Row]

    async def find_many(self, *, where: Mapping[str, str]) -> list[Row]:
        del where
        self.events.append("names")
        return self.rows.copy()

    async def find_unique(self, *, where: Mapping[str, str]) -> Row | None:
        del where
        self.events.append("model")
        return next(iter(self.rows), None)

    async def create(self, *, data: Mapping[str, str]) -> Row:
        del data
        self.events.append("write")
        row = Row()
        self.rows.append(row)
        if self.scenario == "write_failure":
            raise HTTPException(status_code=500)
        return row


@dataclass
class TeamTable:
    scenario: Scenario
    events: list[str]

    async def find_unique(
        self, *, where: Mapping[str, str], include: Mapping[str, bool]
    ) -> Team | None:
        del where, include
        self.events.append("team")
        return None if self.scenario == "missing_team" else Team()


@dataclass
class Database:
    litellm_proxymodeltable: Table
    litellm_teamtable: TeamTable
    lock: asyncio.Lock

    @asynccontextmanager
    async def tx(self, *, timeout: timedelta) -> AsyncGenerator["Database", None]:  # noqa: ASYNC109  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L214
        if timeout != timedelta(seconds=30):
            raise ValueError("unexpected transaction timeout")
        async with self.lock:
            table = self.litellm_proxymodeltable
            before = table.rows.copy()
            table.events.append("begin")
            try:
                yield self
            except HTTPException:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L582
                table.rows[:] = before
                table.events.append("rollback")
                raise
            else:
                table.events.append("commit")

    async def query_raw(self, query: str, *args: int | str) -> list[dict[str, JsonValue]]:
        if "pg_advisory_xact_lock" in query:
            if args != (LOCK_KEY,):
                raise ValueError("unexpected advisory key")
            self.litellm_proxymodeltable.events.append("advisory")
        else:
            self.litellm_proxymodeltable.events.append("row_lock")
        await asyncio.sleep(0)
        return []


@dataclass
class Client:
    db: Database


class TeamRepository:
    table: TeamTable

    def __init__(self, client: Client) -> None:
        self.table = client.db.litellm_teamtable


class ModelRepository:
    table: Table

    def __init__(self, client: Client) -> None:
        self.table = client.db.litellm_proxymodeltable


def seed(scenario: Scenario) -> list[Row]:
    if scenario not in {"create_conflict", "update", "stale", "foreign_owner", "foreign_team"}:
        return []
    row = Row()
    if scenario == "foreign_owner":
        row.created_by = "someone-else"
    if scenario == "foreign_team":
        row.model_info = {"team_id": "other"}
    if scenario == "stale":
        row.updated_at = datetime.fromisoformat("2026-01-01T00:00:00")
    return [row]


class Input(TypedDict):
    scenario: Scenario


class Report(TypedDict):
    events: list[str]
    rows: int
    status: int | None
    error_type: None
    param: None
    code: None


class SlotCall(Protocol):
    def __call__(
        self, prisma_client: Client, *, effective_params: dict[str, JsonValue],
        model_id: str | None, member_write: MemberAutoRouterWrite | None,
    ) -> AbstractAsyncContextManager[Table]: ...


SLOT: Final = cast(SlotCall, endpoints._auto_router_capability_slot)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L521


class UnlicensedCheck(LicenseCheck):
    def __init__(self) -> None:
        self.airgapped_license_data = None


@dataclass
class Router:
    model_group_alias: dict[str, str] = field(default_factory=dict)
    config_deployments: Callable[[], list[dict[str, JsonValue]]] = list


class Proxy(ModuleType):
    _license_check: LicenseCheck = UnlicensedCheck()
    heuristic_v1_tuning_baselines: None = None
    llm_router: Router | None = None
    premium_user: bool = False
    redis_usage_cache: None = None


class DependencyInput(TypedDict):
    config: RequestComplexityRouterConfig
    default_model: str | None
    user_api_key_dict: UserAPIKeyAuth
    team: LiteLLM_TeamTable
    prisma_client: Client
    llm_router: Router


@dataclass
class Policy:
    scenario: Scenario
    events: list[str]

    def authorize_team(
        self, *, user_api_key_dict: UserAPIKeyAuth,
        team: LiteLLM_TeamTable, premium_user: bool,
    ) -> None:
        del user_api_key_dict, team, premium_user
        self.events.append("authorize")
        if self.scenario == "team_denied":
            raise HTTPException(status_code=403)

    async def authorize_dependencies(self, **params: Unpack[DependencyInput]) -> None:
        del params
        self.events.append("dependencies")
        if self.scenario == "dependency_denied":
            raise HTTPException(status_code=403)

    async def publish(self, *, redis_cache: None, object_type: str) -> None:
        del redis_cache
        if object_type != "litellm_proxymodeltable":
            raise ValueError("unexpected publication")
        self.events.append("publish")


def member_for(scenario: Scenario) -> MemberAutoRouterWrite | None:
    if scenario == "plain":
        return None
    updating = scenario in {"update", "stale", "foreign_owner", "foreign_team", "missing_row"}
    return MemberAutoRouterWrite(
        actor=UserAPIKeyAuth(user_id="actor"), team_id="team",
        model_id="router-1" if updating else None, public_name="router", updated_at=None,
        config=RequestComplexityRouterConfig(), default_model=None,
    )


async def write(client: Client, member: MemberAutoRouterWrite | None) -> int | None:
    try:
        async with SLOT(client, effective_params={}, model_id=None, member_write=member) as table:
            await table.create(data={})
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L582
        return error.status_code
    return None


def install(policy: Policy) -> None:
    endpoints.TeamRepository = TeamRepository  # type: ignore[attr-defined,assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L578
    endpoints.ModelRepository = ModelRepository  # type: ignore[attr-defined,assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L255
    endpoints.authorize_member_auto_router_team = policy.authorize_team  # type: ignore[attr-defined]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L584
    endpoints.authorize_member_auto_router_dependencies = policy.authorize_dependencies  # type: ignore[attr-defined,assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L638
    endpoints.publish_config_change = policy.publish  # type: ignore[attr-defined,assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L675


async def answer(input_value: Input) -> Report:
    scenario = input_value["scenario"]
    events: list[str] = []
    table = Table(scenario, events, seed(scenario))
    client = Client(Database(table, TeamTable(scenario, events), asyncio.Lock()))
    policy = Policy(scenario, events)
    proxy = Proxy("litellm.proxy.proxy_server")
    proxy.llm_router = None if scenario == "missing_catalog" else Router()
    member = member_for(scenario)
    saved_proxy = sys.modules.get(proxy.__name__)
    saved_aliases = litellm.model_alias_map
    sys.modules[proxy.__name__] = proxy
    install(policy)
    litellm.model_alias_map = {}
    try:
        if scenario == "concurrent":
            outcomes = await asyncio.gather(write(client, member), write(client, member))
            status = next((value for value in outcomes if value is not None), None)
        else:
            status = await write(client, member)
    finally:
        litellm.model_alias_map = saved_aliases
        if saved_proxy is None:
            del sys.modules[proxy.__name__]
        else:
            sys.modules[proxy.__name__] = saved_proxy
    return Report(
        events=events, rows=len(table.rows), status=status, error_type=None, param=None, code=None
    )


def run(input_value: Input) -> Report:
    parsed = TypeAdapter(Input).validate_python(input_value)
    return asyncio.run(answer(parsed))


litellm.suppress_debug_info = True
