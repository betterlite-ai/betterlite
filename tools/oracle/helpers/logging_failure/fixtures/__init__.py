import calendar
import datetime as dt
from collections.abc import Callable
from dataclasses import dataclass
from typing import Final, Protocol, TypedDict, cast

from litellm._logging import session_id_var, trace_id_var
from litellm.integrations.custom_logger import CustomLogger
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.types.utils import (
    StandardLoggingHiddenParams,
    StandardLoggingMetadata,
    StandardLoggingPayload,
    Usage,
)
from pydantic import JsonValue as Json
from pydantic import TypeAdapter

from .callbacks import Cost, Executor, PayloadBuilder, Probe, Recorders, frozen_datetime

__all__ = [
    "Cost",
    "Executor",
    "Json",
    "Probe",
    "Recorders",
    "Report",
    "build_logging",
    "build_report",
    "float_value",
    "frozen_datetime",
    "list_value",
    "micros",
    "object_value",
    "optional_float",
    "payload_builder",
    "payload_record",
    "snapshot_context",
    "snapshot_details",
    "string_value",
]

payload_builder = PayloadBuilder
JSON: Final = TypeAdapter(Json)


@dataclass
class Report:
    error: Exception
    traceback: str
    start_time: dt.datetime
    end_time: dt.datetime


class Schema(Protocol):
    __required_keys__: frozenset[str]
    __optional_keys__: frozenset[str]


def null_record(schema: Schema) -> dict[str, Json]:
    fields = schema.__required_keys__ | schema.__optional_keys__
    empty: dict[str, Json] = dict.fromkeys(fields)
    return empty


def payload_record(raw: dict[str, Json]) -> dict[str, Json]:
    metadata = null_record(cast(Schema, StandardLoggingMetadata))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L3180
    metadata.update(object_value(raw.get("metadata")))
    hidden = null_record(cast(Schema, StandardLoggingHiddenParams))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L3217
    hidden.update(object_value(raw.get("hidden_params")))
    schema = cast(Schema, StandardLoggingPayload)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L3570
    payload = {key: raw.get(key) for key in schema.__required_keys__}
    for key in schema.__optional_keys__:
        if key in raw:
            payload[key] = raw[key]
    payload["metadata"] = metadata
    payload["hidden_params"] = hidden
    return payload


class ProviderError(Exception):
    headers: dict[str, Json]

    def __init__(self, message: str) -> None:
        super().__init__(message)
        self.message = message


def exception(value: dict[str, Json]) -> Exception:
    name = string_value(value.get("class_name"))
    if not name:
        name = "APIError"
    fields: dict[str, str] = {}
    kind: type[ProviderError] = type(name, (ProviderError,), fields)
    error = kind(string_value(value.get("message")))
    match value.get("headers"):
        case dict(headers):
            error.headers = headers
        case None | bool() | int() | float() | str() | list():
            pass
    return error


def micros(moment: dt.datetime) -> int:
    seconds = calendar.timegm(moment.utctimetuple())
    return seconds * 1_000_000 + moment.microsecond


def optional_moment(value: Json) -> dt.datetime | None:
    match value:
        case str(text):
            return dt.datetime.fromisoformat(text)
        case None | bool() | int() | float() | list() | dict():
            return None


def optional_float(value: Json) -> float | None:
    match value:
        case None | bool() | str() | list() | dict():
            return None
        case int() | float():
            return float(value)


def float_value(value: Json) -> float:
    converted = optional_float(value)
    if converted is None:
        raise ValueError("a cost must be a number")
    return converted


def list_value(value: Json) -> list[Json]:
    match value:
        case list(entries):
            return entries
        case None | bool() | int() | float() | str() | dict():
            return []


def object_value(value: Json) -> dict[str, Json]:
    match value:
        case dict(entries):
            return entries
        case None | bool() | int() | float() | str() | list():
            return {}


def string_value(value: Json) -> str:
    match value:
        case str(text):
            return text
        case None | bool() | int() | float() | list() | dict():
            return ""


class Details(TypedDict, total=False):
    log_event_type: Json
    traceback_exception: Json
    original_response: Json
    response_cost: Json
    combined_usage_object: Usage | None
    standard_logging_object: Json
    litellm_params: Json
    end_time: dt.datetime | None
    has_logged_sync_failure: bool
    has_logged_async_failure: bool


class LogFields(Protocol):
    litellm_params: dict[str, Json]
    model_call_details: Details
    standard_built_in_tools_params: dict[str, Json]


def callbacks(value: Json) -> list[str | Callable[[], None] | CustomLogger] | None:
    if value is None:
        return None
    return [*TypeAdapter(list[str]).validate_python(value)]


def build_logging(init: dict[str, Json], settings: dict[str, Json]) -> Logging:
    dynamic = object_value(init.get("dynamic_callbacks"))
    flags = object_value(init.get("request_logging"))
    kwargs = object_value(init.get("kwargs"))
    session = {"litellm_session_id": kwargs.get("litellm_session_id")}
    logging_obj = Logging(
        model=string_value(init.get("model")),
        messages=init.get("messages"),
        stream=init.get("stream"),
        call_type=string_value(init.get("call_type")),
        start_time=dt.datetime.fromisoformat(string_value(init.get("start_time"))),
        litellm_call_id=string_value(init.get("litellm_call_id")),
        function_id=string_value(init.get("function_id")),
        litellm_trace_id=TypeAdapter(str | None).validate_python(init.get("litellm_trace_id")),
        kwargs=session,
        log_raw_request_response=flags.get("log_raw_request_response") is True,
        supports_correlation_logging=settings.get("supports_correlation_logging") is not False,
    )
    # Install the case's precomputed values after construction so no callback gets initialized.
    fields = cast(LogFields, logging_obj)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/litellm_logging.py#L654-L715
    fields.litellm_params = object_value(init.get("litellm_params"))
    fields.model_call_details["litellm_params"] = fields.litellm_params
    fields.standard_built_in_tools_params = object_value(init.get("standard_built_in_tools_params"))
    logging_obj.standard_callback_dynamic_params = {}
    logging_obj.dynamic_failure_callbacks = callbacks(dynamic.get("failure"))
    logging_obj.dynamic_async_failure_callbacks = callbacks(dynamic.get("async_failure"))
    return logging_obj


def build_report(failure: dict[str, Json], init: dict[str, Json]) -> Report:
    clock = dt.datetime.fromisoformat(string_value(init.get("start_time")))
    start = optional_moment(failure.get("start_time")) or clock
    end = optional_moment(failure.get("end_time")) or clock
    return Report(
        exception(object_value(failure.get("exception"))),
        string_value(failure.get("traceback")),
        start,
        end,
    )


def snapshot_details(logging_obj: Logging) -> Json:
    fields = cast(LogFields, logging_obj)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/litellm_logging.py#L708-L715
    details = fields.model_call_details
    end = details.get("end_time")
    usage = details.get("combined_usage_object")
    return {
        "log_event_type": details.get("log_event_type"),
        "traceback_exception": details.get("traceback_exception"),
        "original_response": details.get("original_response"),
        "response_cost": details.get("response_cost"),
        "combined_usage_object": (
            None if usage is None else JSON.validate_json(usage.model_dump_json())
        ),
        "standard_logging_object": details.get("standard_logging_object"),
        "litellm_params": details.get("litellm_params"),
        "end_time_micros": None if end is None else micros(end),
        "has_logged_sync_failure": details.get("has_logged_sync_failure") is True,
        "has_logged_async_failure": details.get("has_logged_async_failure") is True,
    }


def snapshot_context() -> Json:
    return {
        "trace_id": trace_id_var.get(),
        "session_id": session_id_var.get(),
    }
