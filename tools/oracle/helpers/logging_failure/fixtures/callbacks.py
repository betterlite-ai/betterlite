import asyncio
import datetime as dt
from collections.abc import Callable
from types import SimpleNamespace
from typing import TypeAlias, cast

from litellm.integrations.custom_logger import CustomLogger
from litellm.litellm_core_utils.litellm_logging import Logging
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

Event: TypeAlias = JsonValue | dt.datetime | Exception | Logging


class Probe(CustomLogger):
    def __init__(self, spec: dict[str, JsonValue], calls: list[dict[str, JsonValue]]) -> None:
        initialize = cast(Callable[[], None], super().__init__)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_logger.py#L87-L100
        initialize()
        match spec.get("name"):
            case str(name):
                self.name = name
            case None | bool() | int() | float() | list() | dict():
                self.name = ""
        self.flags: set[str]
        match spec.get("flags"):
            case list(flags):
                self.flags = TypeAdapter(set[str]).validate_python(flags)
            case None | bool() | int() | float() | str() | dict():
                self.flags = set()
        self.calls = calls
        self.stream_flag = False

    @override
    def redacts_messages_itself(self) -> bool:
        return "redacts_messages_itself" in self.flags

    @override
    def log_failure_event(
        self,
        kwargs: dict[str, Event],
        response_obj: JsonValue = None,
        start_time: dt.datetime | None = None,
        end_time: dt.datetime | None = None,
    ) -> None:
        del kwargs, response_obj, start_time, end_time
        self._record("sync")

    @override
    async def async_log_failure_event(
        self,
        kwargs: dict[str, Event],
        response_obj: JsonValue = None,
        start_time: dt.datetime | None = None,
        end_time: dt.datetime | None = None,
    ) -> None:
        del kwargs, response_obj, start_time, end_time
        await asyncio.sleep(0)
        self._record("async")

    def _record(self, method: str) -> None:
        self.calls.append({"logger": self.name, "method": method, "stream": self.stream_flag})
        if f"fail_{method}" in self.flags:
            raise RuntimeError("the probe refused the event")


class Instances(type):
    @override
    def __instancecheck__(cls, instance: JsonValue | dt.datetime | Exception) -> bool:
        match instance:
            case dt.datetime():
                return True
            case None | bool() | int() | float() | str() | list() | dict() | Exception():
                return False


class Clock(metaclass=Instances):
    moment: dt.datetime

    @classmethod
    def now(cls, tz: dt.tzinfo | None = None) -> dt.datetime:
        del tz
        return cls.moment


def frozen_datetime(moment: dt.datetime) -> SimpleNamespace:
    fields = {"moment": moment}
    return SimpleNamespace(datetime=type("Frozen", (Clock,), fields))


class Executor:
    def __init__(self, jobs: list[str]) -> None:
        self.jobs = jobs

    def submit(
        self, function: Callable[[Exception, str], None], error: Exception, trace: str, /
    ) -> None:
        self.jobs.append("sync_failure")
        function(error, trace)


class Recorders:
    def __init__(self) -> None:
        self.calls: list[dict[str, JsonValue]] = []
        self.jobs: list[str] = []
        self.cost: float | None = None


class Cost:
    def __init__(self, recorders: Recorders) -> None:
        self.recorders = recorders

    def __call__(self, *args: Event, **kwargs: Event) -> float | None:
        del args, kwargs
        return self.recorders.cost


class PayloadBuilder:
    def __init__(self, payload: dict[str, JsonValue] | None) -> None:
        self.payload = payload

    def __call__(self, **kwargs: Event) -> dict[str, JsonValue] | None:
        del kwargs
        return self.payload
