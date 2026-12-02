import asyncio
import contextlib
import io
import os
import time
from collections.abc import Mapping
from datetime import UTC, datetime, tzinfo
from functools import partial
from types import SimpleNamespace
from typing import ClassVar, Final, Literal, Self, TypeAlias, TypedDict, assert_never, cast

from litellm.proxy.auth.auth_utils import is_request_body_safe  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_utils.py#L477-L477
from litellm.proxy.batches_endpoints import litellm_executed_batches as executed_batches
from litellm.proxy.batches_endpoints.litellm_executed_batches import (
    BatchInputLine,
    BodyRejection,
    InvalidBatchInput,
    _error_body,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L340-L344
    _resolve_transition,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L381-L384
    _status_code_of,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L335-L337
    _StopWatch,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L393-L408
    _upstream_of,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L228-L243
    batch_error,
    executed_batch_runner_lost,
    litellm_executed_provider_for,
    litellm_executed_provider_of,
    parse_batch_input,
    resolve_litellm_executed_provider,
)
from litellm.router import Router
from pydantic import JsonValue, TypeAdapter, ValidationError
from typing_extensions import override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class ProviderCall(TypedDict):
    op: Literal["provider", "provider_for"]
    credentials: dict[str, JsonValue]


class UpstreamCall(TypedDict):
    op: Literal["upstream"]
    credentials: dict[str, JsonValue]
    provider: str


class ResolveProviderCall(TypedDict):
    op: Literal["resolve_provider"]
    model: str
    team_id: str | None


class DecodeCall(TypedDict):
    op: Literal["decode"]
    raw: str


class ParseCall(TypedDict):
    op: Literal["parse"]
    content: str
    endpoint: Literal[
        "/v1/chat/completions", "/v1/embeddings", "/v1/completions", "/v1/responses"
    ]
    model: str
    allow_client_side_credentials: bool


class TransitionCall(TypedDict):
    op: Literal["transition"]
    current_status: str
    requested: Literal[
        "in_progress", "finalizing", "completed", "failed", "cancelling", "cancelled", "expired"
    ]


class RunnerLostCall(TypedDict):
    op: Literal["runner_lost"]
    status: str
    updated_at: str
    now: str


class StopWatchCall(TypedDict):
    op: Literal["stop_watch"]
    interval_seconds: float
    statuses: list[str | None]
    ticks: list[float]


class BatchErrorCall(TypedDict):
    op: Literal["batch_error"]
    status_code: int
    message: str


class RowErrorCall(TypedDict):
    op: Literal["row_error"]
    status_code: int | None
    message: str


Call: TypeAlias = (
    ProviderCall
    | UpstreamCall
    | ResolveProviderCall
    | DecodeCall
    | ParseCall
    | TransitionCall
    | RunnerLostCall
    | StopWatchCall
    | BatchErrorCall
    | RowErrorCall
)


class Input(TypedDict):
    call: Call
    env: dict[str, str]
    probes: list[bool]
    router_credentials: list[dict[str, JsonValue] | None]


class InputLine(TypedDict):
    custom_id: str
    method: str
    url: str
    body: dict[str, JsonValue]


LINE: Final[TypeAdapter[InputLine]] = TypeAdapter(InputLine)


class Script:
    def __init__(
        self,
        probes: list[bool],
        router_credentials: list[dict[str, JsonValue] | None],
        events: list[JsonValue],
    ) -> None:
        self.probes = list(probes)
        self.router_credentials = list(router_credentials)
        self.statuses: list[str | None] = []
        self.events = events
        self.loads = 0

    async def probe(self, api_base: str, api_key: str | None) -> bool:
        self.events.append({"event": "probe", "api_base": api_base, "api_key": api_key})
        return self.probes.pop(0) if self.probes else False

    def credentials(self, model_id: str, team_id: str | None) -> dict[str, JsonValue] | None:
        self.events.append({"event": "credentials", "model": model_id, "team_id": team_id})
        return self.router_credentials.pop(0) if self.router_credentials else None

    async def load(self) -> str | None:
        self.loads += 1
        return self.statuses.pop(0) if self.statuses else None


class Gate:
    def __init__(self, model: str, *, allow: bool) -> None:
        self._model = model
        self._settings: dict[str, JsonValue] = {}
        if allow:
            self._settings["allow_client_side_credentials"] = True

    def __call__(self, body: Mapping[str, JsonValue]) -> str | None:
        request_body: dict[str, JsonValue] = dict(body)
        general_settings: dict[str, JsonValue] = dict(self._settings)
        try:
            is_request_body_safe(
                request_body=request_body,
                general_settings=general_settings,
                llm_router=None,
                model=self._model,
            )
        except ValueError as error:
            return str(error)
        return None


class FrozenDatetime(datetime):
    instant: ClassVar[datetime] = datetime.fromtimestamp(0, UTC)

    @classmethod
    @override
    def now(cls, tz: tzinfo | None = None) -> Self:
        return cls.fromtimestamp(cls.instant.timestamp(), tz)


class RowFailureError(Exception):
    def __init__(self, status_code: int | None, message: str) -> None:
        super().__init__(message)
        self.status_code = status_code


def line_json(line: BatchInputLine) -> JsonValue:  # ast-grep-ignore: no-one-line-functions
    return JSON.validate_python(LINE.validate_json(line.model_dump_json()))


def upstream_answer(call: UpstreamCall) -> JsonValue:
    upstream = _upstream_of(call["credentials"], call["provider"])
    if upstream is None:
        return {"op": "upstream", "upstream": None}
    return {"op": "upstream", "upstream": {"api_base": upstream[0], "api_key": upstream[1]}}


def decode_answer(call: DecodeCall) -> JsonValue:
    try:
        line = BatchInputLine.model_validate_json(call["raw"].encode())
    except ValidationError:
        return {"op": "decode_refused"}
    return {"op": "decoded", "line": line_json(line)}


def parse_answer(call: ParseCall) -> JsonValue:
    gate = Gate(call["model"], allow=call["allow_client_side_credentials"])
    rejection = cast(BodyRejection, gate)  # cast-ok: the runner's own reject_body adapter  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L211-L212
    parsed = parse_batch_input(call["content"].encode(), call["endpoint"], rejection)
    match parsed:
        case InvalidBatchInput() as invalid:
            return {"op": "parse_invalid", "line_number": invalid.line_number}
        case tuple():
            lines: list[JsonValue] = [line_json(line) for line in parsed]
            return {"op": "parse_lines", "lines": lines}
    assert_never(parsed)


async def stop_watch_answer(call: StopWatchCall, script: Script) -> JsonValue:
    script.statuses = list(call["statuses"])
    watch = _StopWatch(script.load, call["interval_seconds"])
    stopped: list[JsonValue] = []
    for tick in call["ticks"]:
        time.monotonic = partial(float, tick)
        stopped.append(await watch.stopped())
    return {"op": "stop_watch", "stopped": stopped, "loads": script.loads}


async def answer(call: Call, script: Script) -> JsonValue:  # noqa: C901, PLR0911 # one arm per owned callable  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L120-L408
    match call["op"]:
        case "provider":
            return {"op": "provider", "provider": litellm_executed_provider_of(call["credentials"])}
        case "provider_for":
            found = await litellm_executed_provider_for(call["credentials"], script.probe)
            return {"op": "provider_for", "provider": found}
        case "upstream":
            return upstream_answer(call)
        case "resolve_provider":
            stub = SimpleNamespace(get_deployment_credentials_with_provider=script.credentials)
            router = cast(Router, stub)  # cast-ok: the pinned call reads only that method  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L258-L265
            provider = await resolve_litellm_executed_provider(
                router, call["model"], call["team_id"], script.probe
            )
            return {"op": "resolve_provider", "provider": provider}
        case "decode":
            return decode_answer(call)
        case "parse":
            return parse_answer(call)
        case "transition":
            status = _resolve_transition(call["current_status"], call["requested"])
            return {"op": "transition", "status": status}
        case "runner_lost":
            executed_batches.datetime = FrozenDatetime  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/litellm_executed_batches.py#L387-L390
            FrozenDatetime.instant = datetime.fromisoformat(call["now"])
            updated_at = datetime.fromisoformat(call["updated_at"])
            lost = executed_batch_runner_lost(call["status"], updated_at)
            return {"op": "runner_lost", "lost": lost}
        case "stop_watch":
            return await stop_watch_answer(call, script)
        case "batch_error":
            exception = batch_error(call["status_code"], call["message"])
            return {
                "op": "batch_error",
                "status": int(exception.code),
                "type": exception.type,
                "param": exception.param,
                "code": exception.code,
            }
        case "row_error":
            failure = RowFailureError(call["status_code"], call["message"])
            body = JSON.validate_python(_error_body(failure))
            return {"op": "row_error", "status_code": _status_code_of(failure), "body": body}
    assert_never(call)


def run(input_value: Input) -> JsonValue:
    for name, value in input_value["env"].items():
        os.environ[name] = value
    events: list[JsonValue] = []
    script = Script(input_value["probes"], input_value["router_credentials"], events)
    # LiteLLM prints its provider list on an unknown model, which would corrupt the answer JSON
    with contextlib.redirect_stdout(io.StringIO()):
        result = asyncio.run(answer(input_value["call"], script))
    return {"result": result, "events": events}
