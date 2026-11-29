from datetime import datetime
from typing import Final

from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.proxy.pass_through_endpoints import success_handler as success_module
from litellm.proxy.pass_through_endpoints.llm_provider_handlers import (
    tinyfish_passthrough_logging_handler as tinyfish_handler,
)
from litellm.proxy.pass_through_endpoints.success_handler import PassThroughEndpointLogging
from pydantic import JsonValue

from .wire import (
    ASSEMBLY_NAMED,
    BOOL,
    DATETIME,
    DISPATCH_NAMED,
    DispatchResponse,
    HTTPX_RESPONSE,
    JSON_VALUE,
    NORMALIZE_NAMED,
    OBJECT,
    OPTIONAL_BODY,
    RECORDS,
    TEXT,
    TINYFISH_NAMED,
    TRANSCRIBE_NAMED,
    skipped,
    time_text,
)

TINYFISH: Final = tinyfish_handler.TinyFishPassthroughLoggingHandler


# Each probe receives the arguments LiteLLM hands that leaf, and their keys name the leaf.
def record(**kwargs: JsonValue) -> None:
    entry: dict[str, JsonValue]
    slot: str
    named: frozenset[str]
    if "log" in kwargs:
        slot, named = "transcribe", TRANSCRIBE_NAMED
        entry = {
            "kind": "transcribe",
            "response_body": OPTIONAL_BODY.validate_python(kwargs["response_body"]),
            "url_route": TEXT.validate_python(kwargs["url_route"]),
            "result": TEXT.validate_python(kwargs["result"]),
            "request_body": OBJECT.validate_python(kwargs["request_body"]),
        }
    elif "httpx_response" in kwargs:
        reply = HTTPX_RESPONSE.validate_python(kwargs["httpx_response"])
        slot, named = "assembly", ASSEMBLY_NAMED
        entry = {
            "kind": "assembly_ai",
            "request_method": reply.request.method,
            "response_body": OBJECT.validate_python(kwargs["response_body"]),
            "url_route": TEXT.validate_python(kwargs["url_route"]),
            "result": TEXT.validate_python(kwargs["result"]),
        }
    else:
        slot, named = "tinyfish", TINYFISH_NAMED
        entry = {
            "kind": "tinyfish",
            "response_body": OPTIONAL_BODY.validate_python(kwargs["response_body"]),
            "result": TEXT.validate_python(kwargs["result"]),
        }
    entry["start_time"] = time_text(DATETIME.validate_python(kwargs["start_time"]))
    entry["cache_hit"] = BOOL.validate_python(kwargs["cache_hit"])
    if slot != "tinyfish":
        entry["end_time"] = time_text(DATETIME.validate_python(kwargs["end_time"]))
    entry["kwargs"] = skipped(kwargs, named)
    RECORDS[slot] = entry


async def record_dispatch(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_provider_handlers/transcribe_passthrough_logging_handler.py#L124-L135
    *,
    logging_obj: Logging,
    standard_logging_response_object: DispatchResponse | None,  # ast-grep-ignore: no-long-names
    result: str,
    start_time: datetime,
    end_time: datetime,
    cache_hit: bool,
    **kwargs: object,  # ast-grep-ignore: no-loose-types
) -> None:
    del logging_obj, result
    values: dict[str, JsonValue] = {
        name: JSON_VALUE.validate_python(value) for name, value in kwargs.items()
    }
    RECORDS["dispatch"] = {
        "response": JSON_VALUE.validate_python(
            # ast-grep-ignore: no-long-names
            standard_logging_response_object
        ),
        "start_time": time_text(start_time),
        "end_time": time_text(end_time),
        "cache_hit": cache_hit,
        "kwargs": skipped(values, DISPATCH_NAMED),
    }


def record_normalize(**kwargs: JsonValue) -> dict[str, JsonValue]:
    forwarded = skipped(kwargs, NORMALIZE_NAMED)
    return {"standard_logging_response_object": None, "kwargs": forwarded}


def install_probes(handler: PassThroughEndpointLogging) -> None:
    members = {"start_async_run_billing": record}
    probe = type("TinyFishProbe", (TINYFISH,), members)
    object.__setattr__(success_module, "TinyFishPassthroughLoggingHandler", probe)
    assembly = handler.assemblyai_passthrough_logging_handler
    object.__setattr__(assembly, "assemblyai_passthrough_logging_handler", record)
    transcribe = handler.transcribe_passthrough_logging_handler
    object.__setattr__(transcribe, "schedule_priced_job_logging", record)
    object.__setattr__(handler, "normalize_llm_passthrough_logging_payload", record_normalize)
