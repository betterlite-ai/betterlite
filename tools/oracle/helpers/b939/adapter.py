import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, Literal, Required, TypedDict

from fastapi import Request
from litellm.proxy._types import ProxyException, TokenCountRequest
from litellm.proxy.common_request_processing import create_response
from litellm.types.utils import TokenCountResponse
from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)
OBJECT: Final = TypeAdapter(dict[str, JsonValue])
TEXT: Final = TypeAdapter(str)
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PROCESSING_MODULE: Final = "litellm.proxy.common_request_processing"


class CounterRequest(TypedDict):
    model: str
    prompt: str | None
    messages: list[dict[str, JsonValue]] | None
    contents: list[dict[str, JsonValue]] | None
    tools: list[dict[str, JsonValue]] | None
    system: JsonValue | None


COUNTER_REQUEST: Final = TypeAdapter(CounterRequest)


class Call(TypedDict):
    operation: Required[Literal["input_tokens", "compact"]]
    path: Required[str]
    body: Required[JsonValue]
    authorized: Required[bool]
    counter_tokens: Required[int]
    compact_reply: Required[JsonValue]
    compact_failure: Required[bool]


class Input(TypedDict):
    calls: list[Call]


class Counted(TypedDict):
    request: CounterRequest
    call_endpoint: bool


class Processed(TypedDict):
    data: dict[str, JsonValue]
    route_type: str
    model: str | None


class Answer(TypedDict):
    status: int
    body: JsonValue
    counted: list[Counted]
    processed: list[Processed]
    handled: int


# the body read compact_response asks proxy_server for at call time
async def read_body(request: Request | None) -> dict[str, JsonValue]:
    if request is None:
        return {}
    return OBJECT.validate_json(await request.body())


class Script:
    def __init__(self) -> None:
        self.reply: JsonValue = None
        self.failure: bool = False
        self.handled: int = 0


SCRIPT: Final = Script()
PROCESSED: Final[list[Processed]] = []


class FakeLogging(types.SimpleNamespace):
    async def post_call_failure_hook(self, **_kwargs: JsonValue) -> JsonValue:
        del _kwargs
        return None


class FakeSpendCache:
    def __init__(self) -> None:
        self.redis_cache: JsonValue = None


class FakeCounter:
    def __init__(self, total_tokens: int) -> None:
        self.total_tokens = total_tokens
        self.counted: list[Counted] = []

    async def __call__(
        self, *, request: TokenCountRequest, call_endpoint: bool
    ) -> TokenCountResponse:
        recorded: Counted = {
            "request": COUNTER_REQUEST.validate_json(request.model_dump_json()),
            "call_endpoint": call_endpoint,
        }
        self.counted.append(recorded)
        return TokenCountResponse(
            total_tokens=self.total_tokens,
            request_model=request.model,
            model_used=request.model,
            tokenizer_type="openai",
        )


# the proxy_server the endpoints import at call time, holding only what these routes read
class ProxyServer(types.ModuleType):
    general_settings: dict[str, JsonValue]
    jwt_handler: JsonValue
    litellm_proxy_admin_name: str
    llm_router: JsonValue
    master_key: str | None
    model_max_budget_limiter: JsonValue
    open_telemetry_logger: JsonValue
    premium_user: bool
    prisma_client: JsonValue
    proxy_config: JsonValue
    proxy_logging_obj: FakeLogging
    select_data_generator: JsonValue
    spend_counter_cache: FakeSpendCache
    token_counter: FakeCounter
    user_api_base: str | None
    user_api_key_cache: JsonValue
    user_custom_auth: JsonValue
    user_max_tokens: int | None
    user_model: str | None
    user_request_timeout: float | None
    user_temperature: float | None
    version: str | None
    _read_request_body: Callable[[Request | None], Awaitable[dict[str, JsonValue]]]

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.general_settings = {}
        self.jwt_handler = None
        self.litellm_proxy_admin_name = "admin"
        self.llm_router = None
        self.master_key = None
        self.model_max_budget_limiter = None
        self.open_telemetry_logger = None
        self.premium_user = False
        self.prisma_client = None
        self.proxy_config = None
        self.proxy_logging_obj = FakeLogging()
        self.select_data_generator = None
        self.spend_counter_cache = FakeSpendCache()
        self.token_counter = FakeCounter(0)
        self.user_api_base = None
        self.user_api_key_cache = None
        self.user_custom_auth = None
        self.user_max_tokens = None
        self.user_model = None
        self.user_request_timeout = None
        self.user_temperature = None
        self.version = None
        self._read_request_body = read_body


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


class FakeProcessor:
    def __init__(self, data: JsonValue) -> None:
        self.data = data

    async def base_process_llm_request(self, **kwargs: JsonValue) -> JsonValue:
        PROCESSED.append(
            {
                "data": OBJECT.validate_python(self.data),
                "route_type": TEXT.validate_python(kwargs["route_type"]),
                "model": OPTIONAL_TEXT.validate_python(kwargs["model"]),
            }
        )
        if SCRIPT.failure:
            raise RuntimeError("provider failed")
        return SCRIPT.reply

    async def _handle_llm_api_exception(self, **kwargs: JsonValue) -> ProxyException:
        del kwargs
        SCRIPT.handled += 1
        failure: ProxyException = ProxyException(
            message="handled by the exception port",
            type="internal_server_error",
            param=None,
            code=502,
        )
        return failure


class ProcessingModule(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.ProxyBaseLLMRequestProcessing = FakeProcessor
        self.create_response = create_response


PROCESSING: Final = ProcessingModule(PROCESSING_MODULE)
sys.modules[PROCESSING_MODULE] = PROCESSING
