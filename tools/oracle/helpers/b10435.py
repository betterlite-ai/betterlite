from datetime import datetime
from typing import Protocol, TypeAlias, TypedDict

from litellm.constants import LITELLM_DETAILED_TIMING
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.litellm_core_utils.llm_response_utils.response_metadata import (
    ResponseMetadata,
    response_timing_metrics,
)
from litellm.types.utils import CachingDetails, ModelResponse
from pydantic import JsonValue

Metadata: TypeAlias = dict[str, datetime | list[list[float]]]


class Window(TypedDict):
    start: str
    end: str
    received_at: str | None
    windows: list[list[float]] | None
    llm_api_duration_ms: float | None
    cache: CachingDetails | None


class Stamp(TypedDict):
    detailed: bool
    callback_duration_ms: float
    message_copy_duration_ms: float
    api_call_start: str | None
    call_id: str
    model: str | None
    hidden: dict[str, JsonValue]
    api_base: str
    model_id: str


class Input(TypedDict):
    window: Window
    stamp: Stamp | None


class Timing(TypedDict):
    metrics: dict[str, float]


class Stamped(TypedDict):
    keys: list[str]
    hidden: dict[str, JsonValue]


class Details(Protocol):
    model_call_details: dict[str, float | datetime | dict[str, Metadata]]


class MetadataSteps(Protocol):
    def set_timing_metrics(
        self, start_time: datetime, end_time: datetime, logging_obj: Logging
    ) -> None: ...

    def set_hidden_params(
        self, logging_obj: Logging, model: str | None, kwargs: dict[str, JsonValue]
    ) -> None: ...

    def apply(self) -> None: ...


class HiddenGetter(Protocol):
    def get(self, key: str) -> dict[str, JsonValue] | None: ...


class DetailedFlagError(ValueError):
    pass


class MissingHiddenError(ValueError):
    pass


def _logging(window: Window, stamp: Stamp | None) -> Logging:
    logging_obj = Logging(
        model="gpt-4o",
        messages=None,
        stream=False,
        call_type="acompletion",
        start_time=datetime.fromisoformat(window["start"]),
        litellm_call_id="b10435-call" if stamp is None else stamp["call_id"],
        function_id="b10435-function",
    )
    details: Details = logging_obj
    metadata: Metadata = {}
    received_at = window["received_at"]
    if received_at is not None:
        metadata["litellm_received_at"] = datetime.fromisoformat(received_at)
    windows = window["windows"]
    if windows is not None:
        metadata["llm_api_timing_windows"] = windows
    details.model_call_details["litellm_params"] = {"metadata": metadata}
    llm_api_duration_ms = window["llm_api_duration_ms"]
    if llm_api_duration_ms is not None:
        details.model_call_details["llm_api_duration_ms"] = llm_api_duration_ms
    logging_obj.caching_details = window["cache"]
    if stamp is not None:
        logging_obj.callback_duration_ms = stamp["callback_duration_ms"]
        logging_obj.message_copy_duration_ms = stamp["message_copy_duration_ms"]
        api_call_start = stamp["api_call_start"]
        if api_call_start is not None:
            started = datetime.fromisoformat(api_call_start)
            details.model_call_details["api_call_start_time"] = started
    return logging_obj


# update_response_metadata's steps for a result that holds _hidden_params
def _stamped(
    steps: MetadataSteps, answer: HiddenGetter, logging_obj: Logging, window: Window, stamp: Stamp
) -> Stamped:
    steps.set_timing_metrics(
        datetime.fromisoformat(window["start"]), datetime.fromisoformat(window["end"]), logging_obj
    )
    kwargs: dict[str, JsonValue] = {
        "api_base": stamp["api_base"],
        "model_info": {"id": stamp["model_id"]},
    }
    steps.set_hidden_params(logging_obj, stamp["model"], kwargs)
    steps.apply()
    hidden = answer.get("_hidden_params")
    if hidden is None:
        raise MissingHiddenError("the answer holds no hidden params after the stamp")
    return {"keys": list(hidden), "hidden": hidden}


def run(input_value: Input) -> Timing | Stamped:
    window = input_value["window"]
    stamp = input_value["stamp"]
    logging_obj = _logging(window, stamp)
    if stamp is None:
        start = datetime.fromisoformat(window["start"])
        end = datetime.fromisoformat(window["end"])
        return {"metrics": dict(response_timing_metrics(start, end, logging_obj))}
    if stamp["detailed"] != LITELLM_DETAILED_TIMING:
        raise DetailedFlagError("the detailed flag must match LITELLM_DETAILED_TIMING")
    answer = ModelResponse(hidden_params=stamp["hidden"])
    return _stamped(ResponseMetadata(answer), answer, logging_obj, window, stamp)
