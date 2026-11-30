import asyncio
import contextlib
import io
import sys
from types import ModuleType
from typing import Final, NotRequired, TypedDict

from litellm._service_logger import ServiceLogging
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.models.access_group import LiteLLM_AccessGroupTable
from litellm.models.team import LiteLLM_TeamTable
from litellm.models.team_membership import LiteLLM_TeamMembership
from litellm.proxy._types import CallInfo, ProxyException, UserAPIKeyAuth
from litellm.proxy.agent_endpoints.agent_registry import global_agent_registry
from litellm.proxy.auth import auth_checks
from litellm.proxy.common_utils.user_api_key_cache import (
    NO_TEAM_MEMBERSHIP_SENTINEL,
    UserApiKeyCache,
    team_membership_reservation_cache_key,
)
from litellm.proxy.utils import PrismaClient, ProxyLogging
from litellm.types.agents import AgentResponse
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request
from starlette.types import Scope
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ROUTE: Final = "/v1/chat/completions"
TEAM_SPEND: Final = 10.0
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
MEMBERSHIP: Final[TypeAdapter[LiteLLM_TeamMembership]] = TypeAdapter(LiteLLM_TeamMembership)
ACCESS_GROUP: Final[TypeAdapter[LiteLLM_AccessGroupTable]] = TypeAdapter(
    LiteLLM_AccessGroupTable
)
AGENT: Final[TypeAdapter[AgentResponse]] = TypeAdapter(AgentResponse)
# guardrail_helpers imports these two classes from the proxy module at call time
PROXY_TEAM_TABLE: Final = LiteLLM_TeamTable  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/team.py#L86
PROXY_USER_AUTH: Final = UserAPIKeyAuth  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356


class Check(TypedDict):
    scenario: str
    model: str
    team: NotRequired[dict[str, JsonValue]]
    token: NotRequired[dict[str, JsonValue]]
    membership: NotRequired[dict[str, JsonValue]]
    access_group: NotRequired[dict[str, JsonValue]]
    agent: NotRequired[dict[str, JsonValue]]
    skip_budget_checks: NotRequired[bool]


class Input(TypedDict):
    checks: list[Check]


class DenialView(TypedDict):
    type: str
    param: str | None
    code: str


class CheckView(TypedDict):
    scenario: str
    allowed: bool
    error: DenialView | None


# the management objects the checks read, seeded the way the production writes cache them
class Fixture(InMemoryCache):
    def __init__(self, check: Check) -> None:
        super().__init__()
        self.values: dict[str, JsonValue] = {}
        membership = check.get("membership")
        token = check.get("token")
        if membership is not None:
            user_id = TEXT.validate_python(membership["user_id"])
            team_id = TEXT.validate_python(membership["team_id"])
            key = team_membership_reservation_cache_key(user_id=user_id, team_id=team_id)
            typed = MEMBERSHIP.validate_python(membership)
            self.values[key] = JSON.validate_json(typed.model_dump_json())
        elif token is not None:
            token_user = token.get("user_id")
            token_team = token.get("team_id")
            if token_user is not None and token_team is not None:
                key = team_membership_reservation_cache_key(
                    user_id=TEXT.validate_python(token_user),
                    team_id=TEXT.validate_python(token_team),
                )
                self.values[key] = NO_TEAM_MEMBERSHIP_SENTINEL
        group = check.get("access_group")
        if group is not None:
            typed_group = ACCESS_GROUP.validate_python(group)
            group_key = f"access_group_id:{typed_group.access_group_id}"
            self.values[group_key] = JSON.validate_json(typed_group.model_dump_json())

    @override
    def get_cache(self, key: str, **_kwargs: JsonValue) -> JsonValue:
        return self.values.get(key)


class KeyCache(UserApiKeyCache):
    def __init__(self, fixture: Fixture) -> None:
        super().__init__(in_memory_cache=fixture, default_in_memory_ttl=60.0)


# get_current_spend without Redis: every scope reads a spend already over its seeded ceiling
class SpendCounter:
    async def __call__(
        self,
        counter_key: str,
        fallback_spend: float,
        max_budget: float | None = None,
        *,
        fallback_authoritative: bool = False,
    ) -> float:
        del counter_key, fallback_spend, max_budget, fallback_authoritative
        return TEAM_SPEND


# ProxyLogging.__init__ wants a live key cache, a router and Slack; the checks only read this
class QuietLog(ProxyLogging):
    def __init__(self) -> None: ...
    service_logging_obj: ServiceLogging = ServiceLogging()

    @override
    async def budget_alerts(self, type: str, user_info: CallInfo) -> None:
        del type, user_info


# PrismaClient's __init__ wants a live URL; the checks only test the client for presence
class Database(PrismaClient):
    def __init__(self) -> None: ...


class ProxyServer(ModuleType):
    prisma_client: PrismaClient | None
    proxy_logging_obj: ProxyLogging
    user_api_key_cache: UserApiKeyCache
    general_settings: dict[str, JsonValue]
    premium_user: bool
    get_current_spend: SpendCounter
    LiteLLM_TeamTable = PROXY_TEAM_TABLE  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/team.py#L86
    UserAPIKeyAuth = PROXY_USER_AUTH  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356


async def answer_check(check: Check) -> CheckView:
    proxy = ProxyServer(PROXY_MODULE)
    proxy.prisma_client = Database()
    proxy.user_api_key_cache = KeyCache(Fixture(check))
    proxy.proxy_logging_obj = QuietLog()
    proxy.general_settings = {}
    proxy.premium_user = False
    proxy.get_current_spend = SpendCounter()
    sys.modules[PROXY_MODULE] = proxy
    given_token = check.get("token")
    token = AUTH.validate_python(given_token) if given_token is not None else None
    given_team = check.get("team")
    team = TEAM.validate_python(given_team) if given_team is not None else None
    agent = check.get("agent")
    if agent is not None:
        global_agent_registry.agent_list = [AGENT.validate_python(agent)]
    body: dict[str, JsonValue] = {"model": check["model"]}
    headers: list[tuple[bytes, bytes]] = []
    scope: Scope = {"type": "http", "method": "POST", "path": ROUTE, "headers": headers}
    request = Request(scope=scope)
    task: asyncio.Task[bool] = asyncio.create_task(
        auth_checks.common_checks(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L922-L1295
            request_body=body,
            team_object=team,
            user_object=None,
            end_user_object=None,
            global_proxy_spend=None,
            general_settings=proxy.general_settings,
            route=ROUTE,
            llm_router=None,
            proxy_logging_obj=proxy.proxy_logging_obj,
            valid_token=token,
            request=request,
            skip_budget_checks=check.get("skip_budget_checks") is True,
            project_object=None,
        )
    )
    try:
        await task
    except ProxyException as denied:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return {
            "scenario": check["scenario"],
            "allowed": False,
            "error": {"type": denied.type, "param": denied.param, "code": denied.code},
        }
    except Exception:  # noqa: BLE001 - the blocked team is an ordinary exception LiteLLM does not envelope  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L992-L1004
        return {"scenario": check["scenario"], "allowed": False, "error": None}
    return {"scenario": check["scenario"], "allowed": True, "error": None}


def run(input_value: Input) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        answers = [asyncio.run(answer_check(check)) for check in input_value["checks"]]
    return JSON.validate_python(answers)
