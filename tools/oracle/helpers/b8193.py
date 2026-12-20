import asyncio
import contextlib
import io
import sys
from types import ModuleType
from typing import Final, NotRequired, TypedDict

import anyio
import litellm
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.proxy._experimental.mcp_server.sampling_handler import (
    handle_sampling_create_message,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import (
    NO_TEAM_MEMBERSHIP_SENTINEL,
    UserApiKeyCache,
    project_cache_key,
    team_membership_reservation_cache_key,
)
from litellm.proxy.utils import PrismaClient
from mcp.client.session import ClientRequestContext, ClientSession
from mcp.shared.message import SessionMessage
from mcp.types import (
    CreateMessageRequestParams,
    CreateMessageResult,
    CreateMessageResultWithTools,
    ErrorData,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from team_budget_admission import CounterReads

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
PARAMS: Final[TypeAdapter[CreateMessageRequestParams]] = TypeAdapter(CreateMessageRequestParams)
TOKENS: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)

Row = dict[str, JsonValue]


class Input(TypedDict):
    params: Row
    token: NotRequired[Row | None]
    default_model: NotRequired[str | None]
    team: NotRequired[Row | None]
    user: NotRequired[Row | None]
    project: NotRequired[Row | None]
    membership: NotRequired[Row | None]
    budget_denial: NotRequired[str | None]
    headers: NotRequired[dict[str, str] | None]
    client_ip: NotRequired[str | None]
    spends: NotRequired[list[float]]


# the management rows the handler reads, seeded under the keys its cache readers use
class Fixture(InMemoryCache):
    def __init__(self, input_value: Input) -> None:
        super().__init__()
        self.values: dict[str, JsonValue] = {}
        token_row = input_value.get("token")
        if token_row is None:
            return
        auth = TOKENS.validate_python(token_row)
        team = input_value.get("team")
        if auth.team_id is not None and team is not None:
            self.values[f"team_id:{auth.team_id}"] = team
        user = input_value.get("user")
        if auth.user_id is not None and user is not None:
            self.values[auth.user_id] = user
        project = input_value.get("project")
        if auth.project_id is not None and project is not None:
            self.values[project_cache_key(auth.project_id)] = project
        self.seed_membership(input_value, auth)

    def seed_membership(self, input_value: Input, auth: UserAPIKeyAuth) -> None:
        if auth.user_id is None or auth.team_id is None:
            return
        key = team_membership_reservation_cache_key(auth.user_id, auth.team_id)
        membership = input_value.get("membership")
        if membership is None:
            self.values[key] = NO_TEAM_MEMBERSHIP_SENTINEL
            return
        self.values[key] = membership

    @override
    def get_cache(self, key: str, **_kwargs: JsonValue) -> JsonValue:
        return self.values.get(key)


class KeyCache(UserApiKeyCache):
    def __init__(self, fixture: Fixture) -> None:
        super().__init__(in_memory_cache=fixture, default_in_memory_ttl=60.0)


class Database(PrismaClient):
    def __init__(self) -> None: ...


# the proxy's service logger hooks that the cache readers and budget alerts call
class Recorder:
    def __init__(self) -> None:
        self.service_logging_obj: Final = self

    async def budget_alerts(self, **_kwargs: JsonValue) -> None: ...

    async def async_service_success_hook(self, **_kwargs: JsonValue) -> None: ...

    async def async_service_failure_hook(self, **_kwargs: JsonValue) -> None: ...


class ProxyServer(ModuleType):
    prisma_client: PrismaClient | None
    proxy_logging_obj: Recorder
    user_api_key_cache: UserApiKeyCache
    general_settings: dict[str, JsonValue]
    llm_router: None
    proxy_config: None
    get_current_spend: CounterReads


def context_of() -> ClientRequestContext:
    send_stream, receive_stream = anyio.create_memory_object_stream[SessionMessage | Exception](1)
    return ClientRequestContext(
        session=ClientSession(receive_stream, send_stream), request_id="oracle-b8193"
    )


async def answer(
    input_value: Input,
) -> ErrorData | CreateMessageResult | CreateMessageResultWithTools:
    fixture = Fixture(input_value)
    proxy = ProxyServer(PROXY_MODULE)
    proxy.prisma_client = Database()
    proxy.proxy_logging_obj = Recorder()
    proxy.user_api_key_cache = KeyCache(fixture)
    proxy.general_settings = {}
    proxy.llm_router = None
    proxy.proxy_config = None
    spends = input_value.get("spends")
    proxy.get_current_spend = CounterReads([] if spends is None else spends)
    sys.modules[PROXY_MODULE] = proxy
    token_row = input_value.get("token")
    auth = None if token_row is None else TOKENS.validate_python(token_row)
    params = PARAMS.validate_python(input_value["params"])
    return await handle_sampling_create_message(
        context=context_of(),
        params=params,
        default_model=input_value.get("default_model"),
        user_api_key_auth=auth,
        raw_headers=input_value.get("headers"),
        client_ip=input_value.get("client_ip"),
    )


def run(input_value: Input) -> JsonValue:
    saved_suppress = litellm.suppress_debug_info
    # LiteLLM logs below WARNING to stdout, which carries the helper's answer
    litellm.suppress_debug_info = True
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            result = asyncio.run(answer(input_value))
            return JSON.validate_json(result.model_dump_json(exclude_none=True))
    finally:
        litellm.suppress_debug_info = saved_suppress
