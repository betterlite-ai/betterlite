import asyncio
from datetime import datetime
from typing import Final, Protocol, TypedDict, Unpack, runtime_checkable

import httpx
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy.pass_through_endpoints import success_handler as success_module
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    tinyfish_passthrough_logging_handler as tinyfish_handler,
)
from litellm.proxy.pass_through_endpoints.success_handler import PassThroughEndpointLogging
from litellm.proxy.pass_through_endpoints.upstream_usage_headers import (
    UPSTREAM_REPORTED_USAGE_KEY,
    UpstreamReportedUsage,
    apply_upstream_reported_usage,
)
from litellm.types.passthrough_endpoints.pass_through_endpoints import (
    PassthroughStandardLoggingPayload,
)
from litellm.types.utils import Usage
from pydantic import ConfigDict, JsonValue, TypeAdapter

ARBITRARY: Final = ConfigDict(arbitrary_types_allowed=True)
OBJECT: Final = TypeAdapter(dict[str, JsonValue])
OPTIONAL_BODY: Final = TypeAdapter(dict[str, JsonValue] | None)
JSON_VALUE: Final = TypeAdapter(JsonValue)
DATETIME: Final = TypeAdapter(datetime)
TEXT: Final = TypeAdapter(str)
BOOL: Final = TypeAdapter(bool)
HTTPX_RESPONSE: Final = TypeAdapter(httpx.Response, config=ARBITRARY)
PAYLOAD: Final = TypeAdapter(PassthroughStandardLoggingPayload)
MARKER: Final = TypeAdapter(UpstreamReportedUsage)
USAGE: Final = TypeAdapter(Usage)
TINYFISH: Final = tinyfish_handler.TinyFishPassthroughLoggingHandler

TINYFISH_NAMED: Final = frozenset(
    {"logging_obj", "response_body", "result", "start_time", "cache_hit"}
)
ASSEMBLY_NAMED: Final = frozenset(
    {
        "httpx_response",
        "response_body",
        "logging_obj",
        "url_route",
        "result",
        "start_time",
        "end_time",
        "cache_hit",
    }
)
TRANSCRIBE_NAMED: Final = ASSEMBLY_NAMED | {"request_body", "log"}
DISPATCH_NAMED: Final = frozenset(
    {
        "logging_obj",
        "standard_logging_response_object",
        "result",
        "start_time",
        "end_time",
        "cache_hit",
    }
)
NORMALIZE_NAMED: Final = ASSEMBLY_NAMED | {"request_body", "custom_llm_provider"}

RECORDS: Final[dict[str, JsonValue]] = {
    "tinyfish": None,
    "assembly": None,
    "transcribe": None,
    "dispatch": None,
}


class Input(TypedDict):
    url_route: str
    custom_llm_provider: str | None
    request_method: str
    request_headers: dict[str, str]
    response_headers: dict[str, str]
    status_code: int
    body: list[int] | None
    response_body: dict[str, JsonValue] | list[dict[str, JsonValue]] | None
    request_body: dict[str, JsonValue]
    result: str
    start_time: str
    end_time: str
    cache_hit: bool
    payload: PassthroughStandardLoggingPayload


class HandlerCall(TypedDict):
    httpx_response: httpx.Response
    response_body: dict[str, JsonValue] | list[dict[str, JsonValue]] | None
    logging_obj: Logging
    url_route: str
    result: str
    start_time: datetime
    end_time: datetime
    cache_hit: bool
    request_body: dict[str, JsonValue]
    passthrough_logging_payload: PassthroughStandardLoggingPayload
    custom_llm_provider: str | None


@runtime_checkable
class Completion(Protocol):
    def is_tinyfish_route(self, url_route: str, custom_llm_provider: str | None) -> bool: ...
    def is_assemblyai_route(self, url_route: str) -> bool: ...
    def is_azure_speech_route(self, custom_llm_provider: str | None) -> bool: ...

    async def pass_through_async_success_handler(  # ast-grep-ignore: no-long-names
        self, **kwargs: Unpack[HandlerCall]
    ) -> None: ...


INPUT: Final = TypeAdapter(Input)
COMPLETION: Final = TypeAdapter(Completion, config=ARBITRARY)


def time_text(value: object) -> str:
    moment = DATETIME.validate_python(value)
    return moment.isoformat().replace("+00:00", "Z")


def skipped(kwargs: dict[str, object], named: frozenset[str]) -> dict[str, JsonValue]:
    rest = {key: value for key, value in kwargs.items() if key not in named}
    return OBJECT.validate_python(rest)


def record_tinyfish(**kwargs: object) -> None:
    record: dict[str, JsonValue] = {
        "kind": "tinyfish",
        "response_body": OPTIONAL_BODY.validate_python(kwargs["response_body"]),
        "result": TEXT.validate_python(kwargs["result"]),
        "start_time": time_text(kwargs["start_time"]),
        "cache_hit": BOOL.validate_python(kwargs["cache_hit"]),
        "kwargs": skipped(kwargs, TINYFISH_NAMED),
    }
    RECORDS["tinyfish"] = record


def record_assembly(**kwargs: object) -> None:
    reply = HTTPX_RESPONSE.validate_python(kwargs["httpx_response"])
    record: dict[str, JsonValue] = {
        "kind": "assembly_ai",
        "request_method": reply.request.method,
        "response_body": OBJECT.validate_python(kwargs["response_body"]),
        "url_route": TEXT.validate_python(kwargs["url_route"]),
        "result": TEXT.validate_python(kwargs["result"]),
        "start_time": time_text(kwargs["start_time"]),
        "end_time": time_text(kwargs["end_time"]),
        "cache_hit": BOOL.validate_python(kwargs["cache_hit"]),
        "kwargs": skipped(kwargs, ASSEMBLY_NAMED),
    }
    RECORDS["assembly"] = record


def record_transcribe(**kwargs: object) -> None:
    record: dict[str, JsonValue] = {
        "kind": "transcribe",
        "response_body": OPTIONAL_BODY.validate_python(kwargs["response_body"]),
        "url_route": TEXT.validate_python(kwargs["url_route"]),
        "result": TEXT.validate_python(kwargs["result"]),
        "start_time": time_text(kwargs["start_time"]),
        "end_time": time_text(kwargs["end_time"]),
        "cache_hit": BOOL.validate_python(kwargs["cache_hit"]),
        "request_body": OBJECT.validate_python(kwargs["request_body"]),
        "kwargs": skipped(kwargs, TRANSCRIBE_NAMED),
    }
    RECORDS["transcribe"] = record


async def record_dispatch(**kwargs: object) -> None:
    await asyncio.sleep(0)
    record: dict[str, JsonValue] = {
        "response": JSON_VALUE.validate_python(kwargs["standard_logging_response_object"]),
        "start_time": time_text(kwargs["start_time"]),
        "end_time": time_text(kwargs["end_time"]),
        "cache_hit": BOOL.validate_python(kwargs["cache_hit"]),
        "kwargs": skipped(kwargs, DISPATCH_NAMED),
    }
    RECORDS["dispatch"] = record


def record_normalize(**kwargs: object) -> dict[str, JsonValue]:
    forwarded = skipped(kwargs, NORMALIZE_NAMED)
    return {"standard_logging_response_object": None, "kwargs": forwarded}


def install_probes(handler: PassThroughEndpointLogging) -> None:
    members = {"start_async_run_billing": record_tinyfish}
    probe = type("TinyFishProbe", (TINYFISH,), members)
    object.__setattr__(success_module, "TinyFishPassthroughLoggingHandler", probe)
    assembly = handler.assemblyai_passthrough_logging_handler
    object.__setattr__(assembly, "assemblyai_passthrough_logging_handler", record_assembly)
    transcribe = handler.transcribe_passthrough_logging_handler
    object.__setattr__(transcribe, "schedule_priced_job_logging", record_transcribe)
    object.__setattr__(handler, "normalize_llm_passthrough_logging_payload", record_normalize)
    object.__setattr__(handler, "_injected_log_dispatch", record_dispatch)


def make_response(case: Input) -> httpx.Response:
    request = httpx.Request(
        case["request_method"], case["url_route"], headers=case["request_headers"]
    )
    if case["body"] is None:
        return httpx.Response(
            case["status_code"],
            headers=case["response_headers"],
            request=request,
            stream=httpx.ByteStream(b""),
        )
    content = bytes(case["body"])
    return httpx.Response(
        case["status_code"], content=content, headers=case["response_headers"], request=request
    )


def make_logging(case: Input) -> tuple[Logging, dict[str, object]]:
    logging_obj = Logging(
        model="",
        messages=None,
        stream=False,
        call_type="pass_through_endpoint",
        start_time=DATETIME.validate_python(case["start_time"]),
        litellm_call_id="b3607-call",
        function_id="b3607",
    )
    store: dict[str, object] = {}
    logging_obj.model_call_details = store
    return logging_obj, store


def submit(view: Completion, case: Input, logging_obj: Logging) -> None:
    reply = make_response(case)
    apply_upstream_reported_usage(logging_obj, reply.headers)
    call: HandlerCall = {
        "httpx_response": reply,
        "response_body": case["response_body"],
        "logging_obj": logging_obj,
        "url_route": case["url_route"],
        "result": case["result"],
        "start_time": DATETIME.validate_python(case["start_time"]),
        "end_time": DATETIME.validate_python(case["end_time"]),
        "cache_hit": case["cache_hit"],
        "request_body": case["request_body"],
        "passthrough_logging_payload": case["payload"],
        "custom_llm_provider": case["custom_llm_provider"],
    }
    asyncio.run(view.pass_through_async_success_handler(**call))


def marker(value: object) -> JsonValue:
    if value is None:
        return None
    usage = MARKER.validate_python(value)
    return {"response_cost": usage.response_cost, "total_tokens": usage.total_tokens}


def combined(value: object) -> JsonValue:
    if value is None:
        return None
    usage = USAGE.validate_python(value)
    return JSON_VALUE.validate_json(usage.model_dump_json())


def payload_of(store: dict[str, object]) -> JsonValue:
    payload = PAYLOAD.validate_python(store.get("passthrough_logging_payload"))
    return JSON_VALUE.validate_python(payload)


def details(store: dict[str, object]) -> JsonValue:
    return {
        "passthrough_logging_payload": payload_of(store),
        "response_cost": JSON_VALUE.validate_python(store.get("response_cost")),
        "upstream_reported_usage": marker(store.get(UPSTREAM_REPORTED_USAGE_KEY)),
        "combined_usage_object": combined(store.get("combined_usage_object")),
    }


def early_exit_record() -> JsonValue:
    for key in ("tinyfish", "assembly", "transcribe"):
        record = RECORDS[key]
        if record is not None:
            return record
    return None


def path_name(view: Completion, case: Input) -> str:
    provider = case["custom_llm_provider"]
    candidates: list[tuple[bool, str]] = [
        (RECORDS["tinyfish"] is not None, "tinyfish_async_run"),
        (RECORDS["assembly"] is not None, "assembly_ai_log"),
        (RECORDS["transcribe"] is not None, "transcribe_schedule"),
        (RECORDS["dispatch"] is not None, "normalize"),
        (view.is_tinyfish_route(case["url_route"], provider), "tinyfish_skip"),
        (
            view.is_assemblyai_route(case["url_route"])
            and not view.is_azure_speech_route(provider),
            "assembly_ai_skip",
        ),
    ]
    for taken, name in candidates:
        if taken:
            return name
    return "langfuse_skip"


def clear_records() -> None:
    RECORDS["tinyfish"] = None
    RECORDS["assembly"] = None
    RECORDS["transcribe"] = None
    RECORDS["dispatch"] = None


def run(input_value: Input) -> dict[str, JsonValue]:
    case = INPUT.validate_python(input_value)
    clear_records()
    handler = PassThroughEndpointLogging()
    install_probes(handler)
    view = COMPLETION.validate_python(handler)
    logging_obj, store = make_logging(case)
    submit(view, case, logging_obj)
    return {
        "path": path_name(view, case),
        "early_exit": early_exit_record(),
        "dispatch": RECORDS["dispatch"],
        "details": details(store),
    }
