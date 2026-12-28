import asyncio
import datetime as dt
from collections import UserDict
from collections.abc import Iterator, Mapping
from contextlib import closing
from typing import Final, Literal, NoReturn, Protocol, runtime_checkable

import httpx
import pytest
from completion_server import GOOD_KEY, GOOD_MODEL, model_response
from pydantic import InstanceOf, JsonValue, TypeAdapter
from test_native_router_call import deployment, generic_error_payload
from test_router_calls import PROMPT, Answer
from test_text_completion import TextServer

import betterlite._native as native
from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT, CallValue, response_format_value
from betterlite._completion.completion import settle_outcome
from betterlite._router import calls, settings
from betterlite._router.calls import request_text
from betterlite._tool_calls import TOOL_CALLS
from betterlite.exceptions import BadRequestError, Timeout
from betterlite.types.utils import ModelResponseStream

DEADLINE: Final = 23.5
STARTED: Final = dt.datetime(2025, 6, 1, tzinfo=dt.timezone(dt.timedelta(hours=2)))
ADDRESS: Final[TypeAdapter[tuple[str, int]]] = TypeAdapter(tuple[str, int])
PTU_TERMS: Final[dict[str, JsonValue]] = {
    "team_id": "tenant", "ptu_count": 1, "cost_per_ptu_per_hour": 4,
    "ptu_effective_from": "2025-01-01T00:00:00Z",
}


def check_chat_timeout(entry: dict[str, JsonValue], *, asynchronous: bool) -> None:
    timeout = httpx.Timeout(8, connect=1)
    router = Router([entry], num_retries=0, default_litellm_params={
        "model": "chat", "timeout": timeout, "acompletion": asynchronous,
    })
    copied = router.default_litellm_params["timeout"]
    assert copied is not timeout
    assert router.chat.params["timeout"] == timeout
    assert router.chat.params["timeout"] is copied
    outcome = router.chat.completions.create(messages=PROMPT)
    assert model_response(asyncio.run(settle_outcome(outcome))).model == GOOD_MODEL


class NativeRecorder(list[dict[str, JsonValue]]):
    def __call__(self, text: str, tools: native.NativeToolCalls) -> native.NativeRouter:
        assert tools is TOOL_CALLS
        self.append(JSON_OBJECT.validate_json(text))
        return native.NativeRouter(text, tools)


@pytest.fixture(autouse=False)
def recorded() -> Iterator[list[dict[str, JsonValue]]]:
    recorder = NativeRecorder()
    original = settings.native_router
    settings.native_router = recorder
    try:
        yield recorder
    finally:
        settings.native_router = original


class ChatRecorder(list[dict[str, JsonValue]]):
    def __call__(self, model: str, messages: JsonValue, kwargs: dict[str, CallValue]) -> str:
        text = request_text(model, messages, kwargs)
        self.append(JSON_OBJECT.validate_json(text))
        return text

    def dispatch(self, router: Router) -> dict[str, JsonValue]:
        calls.request_text = self
        try:
            outcome = router.chat.completions.create(messages=PROMPT, model="chat")
            asyncio.run(settle_outcome(outcome))
        finally:
            calls.request_text = request_text
        (request,) = self
        return request


def capture_chat(
    defaults: Mapping[str, CallValue], *, deployed: Mapping[str, CallValue] | None = None,
) -> tuple[Router, dict[str, JsonValue], dict[str, JsonValue]]:
    with closing(TextServer()) as server:
        entry = deployment("chat", f"openai/{GOOD_MODEL}", server.url, GOOD_KEY)
        params: dict[str, CallValue] = {**JSON_OBJECT.validate_python(entry["litellm_params"])}
        if deployed is not None:
            params.update(deployed)
        model: dict[str, CallValue] = {**entry, "litellm_params": params}
        router = Router([model], num_retries=0, default_litellm_params=defaults)
        request = ChatRecorder().dispatch(router)
        (sent,) = server.calls
    return router, request, sent["body"]


def metadata_rows(key: str) -> list[dict[str, CallValue]]:
    return [
        {"model_name": "chat", "litellm_params": {"model": "openai/gpt-4o", key: {"at": value}}}
        for value in (STARTED, STARTED.isoformat())
    ]


def format_rows(key: str) -> list[dict[str, CallValue]]:
    metadata = UserDict({"events": [UserDict({"at": STARTED})]})
    params = {"model": "os.environ/ROUTER_MODEL", key: metadata}
    return [
        {"model_name": "chat", "litellm_params": {**params, "response_format": value}}
        for value in (Answer, response_format_value(Answer))
    ]


def check_format_defaults() -> Router:
    options: dict[str, CallValue] = {"response_format": Answer, "logit_bias": {12: -3}}
    params: dict[str, CallValue] = {"model": "openai/gpt-4o", **options}
    model: dict[str, CallValue] = {"model_name": "structured", "litellm_params": params}
    router = Router([model], default_litellm_params=options)
    assert params["response_format"] is Answer
    assert params["logit_bias"] == {12: -3}
    assert router.default_litellm_params["response_format"] is Answer
    assert router.default_litellm_params["logit_bias"] is not options["logit_bias"]
    return router


def pricing_rows(per_second: int, *, database: bool) -> list[dict[str, JsonValue]]:
    plain: dict[str, JsonValue] = {}
    terms = PTU_TERMS.copy()
    if database:
        terms["db_model"] = True
    return [
        {
            "model_name": name,
            "litellm_params": {
                "model": "gpt-4o", "input_cost_per_token": price, "cost_per_second": per_second,
            },
            "model_info": {
                "id": name, "input_cost_per_token": 1, "tenant": name, "mode": mode,
                **(terms if name == "custom" else plain),
            },
        }
        for name, price, mode in (("custom", 0.007, "responses"), ("other-price", 0.003, "chat"))
    ]


def check_chat_mapping(*, asynchronous: bool) -> dict[str, JsonValue]:
    nested = UserDict({"at": STARTED})
    metadata = UserDict({"events": [nested]})
    fields = {"metadata": metadata, "litellm_metadata": metadata}
    router, request, _body = capture_chat({**fields, "acompletion": asynchronous}, deployed=fields)
    deployed = router.model_list[0]["litellm_params"]
    encoded: dict[str, JsonValue] = {"events": [{"at": STARTED.isoformat()}]}
    original = {"events": [UserDict({"at": STARTED})]}
    extras: dict[str, dict[str, None]] = {
        "metadata": {"caching_groups": None},
        "litellm_metadata": {},
    }
    for key, extra in extras.items():
        assert deployed[key] == encoded
        assert request[key] == {**encoded, **extra}
        copied = router.default_litellm_params[key]
        assert copied.__class__ is UserDict
        assert copied == {**original, **extra}
    assert metadata == original
    assert metadata["events"][0] is nested
    assert router.chat.params is router.default_litellm_params
    return encoded


def check_chat_params(
    recorded: list[dict[str, JsonValue]], *, asynchronous: bool,
) -> tuple[JsonValue, JsonValue]:
    started = dt.datetime(2025, 6, 1, tzinfo=dt.UTC)
    local = started.astimezone(dt.timezone(dt.timedelta(hours=2)))
    defaults: dict[str, CallValue] = {
        "acompletion": asynchronous, "logit_bias": {12: -3}, "model": "other",
        "metadata": {"labels": {1: "first"}, "started": started},
        "litellm_metadata": {"events": [local]},
    }
    router, request, body = capture_chat(defaults)
    (settings,) = recorded
    params = JSON_OBJECT.validate_python(settings["default_litellm_params"])
    metadata = {"labels": {"1": "first"}, "started": "2025-06-01T00:00:00Z"}
    assert params["metadata"] == metadata
    assert request["metadata"] == {**metadata, "caching_groups": None}
    assert params["litellm_metadata"] == request["litellm_metadata"] == {
        "events": ["2025-06-01T02:00:00+02:00"],
    }
    assert router.chat.params["logit_bias"] == defaults["logit_bias"] == {12: -3}
    assert defaults["metadata"] == {"labels": {1: "first"}, "started": started}
    assert router.chat.params["metadata"] == {
        "labels": {1: "first"}, "started": started, "caching_groups": None,
    }
    assert defaults["litellm_metadata"] == {"events": [local]}
    assert router.chat.params["litellm_metadata"] == defaults["litellm_metadata"]
    return body["model"], body["logit_bias"]


class MockEncoder(Protocol):
    def __call__(self, value: CallValue, model: str, provider: str) -> JsonValue: ...


@runtime_checkable
class MockDispatch(Protocol):
    mock_response_value: MockEncoder


class MockRecorder(list[CallValue]):
    def __call__(self, value: CallValue, model: str, provider: str) -> NoReturn:
        self.append(value)
        raise BadRequestError("captured mock", model, provider)


def check_stream_mock(entry: dict[str, JsonValue]) -> None:
    chunk = ModelResponseStream(id="default")
    replacement = ModelResponseStream(id="replacement")
    router = Router([entry], default_litellm_params={"mock_response": chunk})
    received = MockRecorder()
    adapter: TypeAdapter[MockDispatch] = TypeAdapter(InstanceOf[MockDispatch])
    dispatch = adapter.validate_python(calls)
    original = dispatch.mock_response_value
    dispatch.mock_response_value = received
    try:
        with pytest.raises(BadRequestError, match="captured mock"):
            router.completion("chat", PROMPT, stream=True)
        with pytest.raises(BadRequestError, match="captured mock"):
            router.completion("chat", PROMPT, stream=True, mock_response=replacement)
        with pytest.raises(BadRequestError, match="captured mock"):
            asyncio.run(router.acompletion("chat", PROMPT, stream=True))
        with pytest.raises(BadRequestError, match="captured mock"):
            asyncio.run(router.acompletion("chat", PROMPT, stream=True, mock_response=replacement))
    finally:
        dispatch.mock_response_value = original
    sync, override, asynchronous, async_override = received
    assert sync is asynchronous is router.default_litellm_params["mock_response"] is chunk
    assert override is async_override is replacement


class ProbeRouter(Router):
    async def generic_stream(self) -> None:
        body = (
            '{"call_type":"text_completion","args":{"model":"group","prompt":"hi",'
            '"stream":true,"timeout":7}}'
        )
        failure = await generic_error_payload(self._native_router, body)
        assert failure["type"] == "Timeout"


class PendingRequest:
    def __init__(self) -> None:
        self.arrivals: list[float] = []

    async def accept(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            await reader.readuntil(b"\r\n\r\n")
            self.arrivals.append(asyncio.get_running_loop().time())
            await asyncio.wait_for(reader.read(), timeout=30)
        finally:
            writer.close()
            await writer.wait_closed()

    async def measure(
        self, method: Literal["sync", "async", "generic"], constructor: float | None,
        deployed: float | None = None, requested: float | None = None,
    ) -> float:
        async with await asyncio.start_server(self.accept, "127.0.0.1", 0) as server:
            host, port = ADDRESS.validate_python(next(iter(server.sockets)).getsockname())
            name = "gpt-3.5-turbo-instruct" if method == "generic" else GOOD_MODEL
            entry = deployment("group", f"openai/{name}", f"http://{host}:{port}/v1", GOOD_KEY)
            if deployed is not None:
                params = JSON_OBJECT.validate_python(entry["litellm_params"])
                entry["litellm_params"] = {**params, "stream_timeout": deployed}
            router = ProbeRouter(
                [entry], num_retries=0, timeout=constructor,
                default_litellm_params=None if method == "generic" else {"stream_timeout": 4},
            )
            if method == "generic":
                await router.generic_stream()
            else:
                pending = asyncio.to_thread(
                    router.completion, "group", PROMPT, stream=True, timeout=7,
                    stream_timeout=requested,
                ) if method == "sync" else router.acompletion(
                    "group", PROMPT, stream=True, timeout=7, stream_timeout=requested,
                )
                with pytest.raises(Timeout):
                    await pending
            (received,) = self.arrivals
            return asyncio.get_running_loop().time() - received


async def stream_deadlines(kind: Literal["chat", "generic"]) -> tuple[float, ...]:
    async with asyncio.timeout(35):
        if kind == "chat":
            sync, asynchronous, deployment_limit, request_limit = await asyncio.gather(
                PendingRequest().measure("sync", 5), PendingRequest().measure("async", 5),
                PendingRequest().measure("sync", 5, deployed=10),
                PendingRequest().measure("async", 5, deployed=10, requested=2),
            )
            return sync, asynchronous, deployment_limit, request_limit
        left, right = await asyncio.gather(
            PendingRequest().measure("generic", None), PendingRequest().measure("generic", 5),
        )
        return left, right
