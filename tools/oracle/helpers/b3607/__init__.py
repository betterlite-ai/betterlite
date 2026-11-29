import asyncio

import httpx
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy.pass_through_endpoints.success_handler import PassThroughEndpointLogging
from litellm.proxy.pass_through_endpoints.upstream_usage_headers import (
    UPSTREAM_REPORTED_USAGE_KEY,
    apply_upstream_reported_usage,
)
from pydantic import JsonValue

from .probes import install_probes, record_dispatch
from .wire import (
    COMPLETION,
    DATETIME,
    INPUT,
    JSON_VALUE,
    MARKER,
    PAYLOAD,
    RECORDS,
    USAGE,
    Completion,
    HandlerCall,
    Input,
)


def make_response(case: Input) -> httpx.Response:
    request = httpx.Request(
        case["request_method"], case["url_route"], headers=case["request_headers"]
    )
    body = case["body"]
    if body is None:
        return httpx.Response(
            case["status_code"],
            headers=case["response_headers"],
            request=request,
            stream=httpx.ByteStream(b""),
        )
    return httpx.Response(
        case["status_code"], content=bytes(body), headers=case["response_headers"], request=request
    )


def make_logging(case: Input) -> tuple[Logging, dict[str, JsonValue]]:
    logging_obj = Logging(
        model="",
        messages=None,
        stream=False,
        call_type="pass_through_endpoint",
        start_time=DATETIME.validate_python(case["start_time"]),
        litellm_call_id="b3607-call",
        function_id="b3607",
    )
    store: dict[str, JsonValue] = {}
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


def marker(value: JsonValue) -> JsonValue:
    if value is None:
        return None
    usage = MARKER.validate_python(value)
    return {"response_cost": usage.response_cost, "total_tokens": usage.total_tokens}


def combined(value: JsonValue) -> JsonValue:
    if value is None:
        return None
    usage = USAGE.validate_python(value)
    return JSON_VALUE.validate_json(usage.model_dump_json())


def payload_of(store: dict[str, JsonValue]) -> JsonValue:
    payload = PAYLOAD.validate_python(store.get("passthrough_logging_payload"))
    return JSON_VALUE.validate_python(payload)


def details(store: dict[str, JsonValue]) -> JsonValue:
    return {
        "passthrough_logging_payload": payload_of(store),
        "response_cost": JSON_VALUE.validate_python(store.get("response_cost")),
        "upstream_reported_usage": marker(store.get(UPSTREAM_REPORTED_USAGE_KEY)),
        "combined_usage_object": combined(store.get("combined_usage_object")),
    }


def early_exit_record() -> JsonValue:
    for key in ("tinyfish", "assembly", "transcribe"):
        stored = RECORDS[key]
        if stored is not None:
            return stored
    return None


def path_name(view: Completion, case: Input) -> str:
    provider = case["custom_llm_provider"]
    url_route = case["url_route"]
    for key, name in (
        ("tinyfish", "tinyfish_async_run"),
        ("assembly", "assembly_ai_log"),
        ("transcribe", "transcribe_schedule"),
        ("dispatch", "normalize"),
    ):
        if RECORDS[key] is not None:
            return name
    if view.is_tinyfish_route(url_route, provider):
        return "tinyfish_skip"
    if view.is_assemblyai_route(url_route) and not view.is_azure_speech_route(provider):
        return "assembly_ai_skip"
    return "langfuse_skip"


def clear_records() -> None:
    RECORDS["tinyfish"] = None
    RECORDS["assembly"] = None
    RECORDS["transcribe"] = None
    RECORDS["dispatch"] = None


def run(input_value: Input) -> dict[str, JsonValue]:
    case = INPUT.validate_python(input_value)
    clear_records()
    handler = PassThroughEndpointLogging(log_dispatch=record_dispatch)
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
