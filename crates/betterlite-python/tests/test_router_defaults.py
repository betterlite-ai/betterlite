import asyncio
import importlib
from collections.abc import Iterator
from contextlib import closing
from copy import deepcopy
from typing import Final, Literal, Protocol, overload

import pytest
import test_native_router_cooldown as cooldown
from completion_server import (
    BROKEN_MODEL,
    CHAT_PATH,
    GOOD_MODEL,
    CompletionServer,
    completion_payload,
)
from endpoint_server import GOOD_KEY, RESPONSES, EndpointServer
from pydantic import JsonValue, TypeAdapter
from test_model_info import REFERENCE_COST
from test_native_router_cooldown import deployment
from test_router_calls import PROMPT, drain, reply, stream_of
from test_router_class import DEFAULT_TIMEOUT, REFERENCE, DeadlineRouter, ReferenceSets
from typing_extensions import TypedDict

import betterlite
from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._completion.completion import settle_outcome
from betterlite._completion.stream import chunk_from_wire
from betterlite._completion.wire import CHUNK
from betterlite.exceptions import BadRequestError, InternalServerError
from betterlite.types.utils import ModelResponseStream

BARE_MODEL: Final = "gpt-4o-mini"
DEFAULT_TOOLS: Final[list[JsonValue]] = [{"type": "function", "function": {"name": "default"}}]
DEPLOYMENT_TOOLS: Final[list[JsonValue]] = [{"type": "function", "function": {"name": "region"}}]
REQUEST_TOOLS: Final[list[JsonValue]] = [{"type": "function", "function": {"name": "lookup"}}]
ADDRESS: Final[TypeAdapter[tuple[str, int]]] = TypeAdapter(tuple[str, int])
GLOBAL_DEADLINE: Final = 23.5
PROBE_LIMIT: Final = 30
provider = cooldown.provider


class ToolOverrides(TypedDict, total=False):
    tools: list[JsonValue]
    tool_choice: str


OVERRIDES: Final[ToolOverrides] = {"tools": REQUEST_TOOLS, "tool_choice": "none"}


@pytest.fixture(autouse=True)
def restore_model_costs() -> Iterator[None]:
    costs = betterlite.model_cost.copy()
    reference = deepcopy(REFERENCE_COST.model_cost)
    models = betterlite.open_ai_chat_completion_models.copy()
    suppress_debug = betterlite.suppress_debug_info
    try:
        yield
    finally:
        betterlite.model_cost.clear()
        betterlite.model_cost.update(costs)
        REFERENCE_COST.model_cost.clear()
        REFERENCE_COST.model_cost.update(reference)
        betterlite.open_ai_chat_completion_models.intersection_update(models)
        betterlite.suppress_debug_info = suppress_debug


@pytest.fixture(autouse=False)
def tool_server(monkeypatch: pytest.MonkeyPatch) -> Iterator[EndpointServer]:
    monkeypatch.setitem(RESPONSES, CHAT_PATH, completion_payload(GOOD_MODEL))
    with closing(EndpointServer()) as server:
        yield server


@pytest.mark.parametrize("mode", ["sync", "async"])
@pytest.mark.parametrize(
    ("selected", "overrides", "expected"),
    [
        pytest.param(GOOD_MODEL, {}, (DEPLOYMENT_TOOLS, "required"), id="deployment-wins"),
        pytest.param(BARE_MODEL, {}, (DEFAULT_TOOLS, "auto"), id="defaults-fill-absent"),
        pytest.param(
            GOOD_MODEL, OVERRIDES, (DEPLOYMENT_TOOLS + REQUEST_TOOLS, "none"),
            id="deployment-then-request",
        ),
        pytest.param(BARE_MODEL, OVERRIDES, (REQUEST_TOOLS, "none"), id="request-wins"),
        pytest.param(
            GOOD_MODEL, {"tools": REQUEST_TOOLS}, (DEPLOYMENT_TOOLS + REQUEST_TOOLS, "required"),
            id="deployment-choice-with-request-tools",
        ),
        pytest.param(
            BARE_MODEL, {"tool_choice": "none"}, (DEFAULT_TOOLS, "none"),
            id="default-tools-with-request-choice",
        ),
        pytest.param(
            GOOD_MODEL, {"tool_choice": "auto"}, (DEPLOYMENT_TOOLS, "auto"),
            id="explicit-choice-equals-default",
        ),
    ],
)
def test_build_tool_defaults(
    tool_server: EndpointServer, selected: str, overrides: ToolOverrides,
    expected: tuple[list[JsonValue], str], mode: Literal["sync", "async"],
) -> None:
    base = f"{tool_server.url}/v1"
    equipped = deployment(base, GOOD_MODEL, GOOD_KEY, 1 if selected == GOOD_MODEL else 2)
    bare = deployment(base, BARE_MODEL, GOOD_KEY, 1 if selected == BARE_MODEL else 2)
    params = JSON_OBJECT.validate_python(equipped["litellm_params"])
    equipped["litellm_params"] = {**params, "tools": DEPLOYMENT_TOOLS, "tool_choice": "required"}
    defaults: dict[str, CallValue] = {"tools": DEFAULT_TOOLS, "tool_choice": "auto"}
    router = Router([equipped, bare], num_retries=0, default_litellm_params=defaults)
    match mode:
        case "sync":
            _ = router.completion("group", PROMPT, **overrides)
        case "async":
            _ = asyncio.run(router.acompletion("group", PROMPT, **overrides))
    (sent,) = tool_server.calls
    body = JSON_OBJECT.validate_json(sent["body"])
    assert sent["path"] == CHAT_PATH
    assert body["model"] == selected
    assert (body["tools"], body["tool_choice"]) == expected


@pytest.mark.parametrize("asynchronous", [False, True])
def test_build_chat_tool_defaults(tool_server: EndpointServer, *, asynchronous: bool) -> None:
    entry = deployment(f"{tool_server.url}/v1", GOOD_MODEL, GOOD_KEY, 1)
    params = JSON_OBJECT.validate_python(entry["litellm_params"])
    entry["litellm_params"] = {
        **params, "tools": DEPLOYMENT_TOOLS, "tool_choice": "required", "timeout": 8,
    }
    chat_timeout = 2
    defaults: dict[str, CallValue] = {
        "tools": DEFAULT_TOOLS, "tool_choice": "auto",
        "timeout": chat_timeout, "acompletion": asynchronous,
    }
    router = DeadlineRouter([entry], num_retries=0, default_litellm_params=defaults)
    asyncio.run(settle_outcome(router.chat.completions.create(PROMPT, model="group")))
    (sent,) = tool_server.calls
    body = JSON_OBJECT.validate_json(sent["body"])
    assert body["tools"] == DEPLOYMENT_TOOLS + DEFAULT_TOOLS
    assert body["tool_choice"] == "auto"
    assert router.attempt_timeout == chat_timeout


class SilentProvider:
    def __init__(self) -> None:
        self.requests: list[tuple[bytes, float]] = []

    async def hold(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            headers = await reader.readuntil(b"\r\n\r\n")
            self.requests.append((headers.splitlines()[0], asyncio.get_running_loop().time()))
            await asyncio.wait_for(reader.read(), timeout=PROBE_LIMIT)
        finally:
            writer.close()
            await writer.wait_closed()


async def measure_deadline(constructor: float | None) -> float:
    provider = SilentProvider()
    server = await asyncio.start_server(provider.hold, "127.0.0.1", 0)
    async with server:
        host, port = ADDRESS.validate_python(next(iter(server.sockets)).getsockname())
        entry = deployment(f"http://{host}:{port}/v1", "gpt-3.5-turbo-instruct", GOOD_KEY, 1)
        router = DeadlineRouter([entry], timeout=constructor, num_retries=0)
        error = await asyncio.wait_for(router.stream_error(), timeout=PROBE_LIMIT)
        expired = asyncio.get_running_loop().time()
    assert error["type"] == "Timeout"
    ((path, received),) = provider.requests
    assert path.startswith(b"POST /v1/completions ")
    return expired - received


async def stream_deadlines() -> tuple[float, float]:
    inherited, explicit = await asyncio.gather(measure_deadline(None), measure_deadline(5))
    return inherited, explicit


@pytest.fixture(autouse=False)
def restore_timeout() -> Iterator[None]:
    original = betterlite.request_timeout, betterlite.request_timeout_explicitly_set
    try:
        yield
    finally:
        betterlite.request_timeout, betterlite.request_timeout_explicitly_set = original


@pytest.mark.usefixtures("restore_timeout")
@pytest.mark.parametrize("source", ["package", "environment"])
def test_build_stream_timeout(monkeypatch: pytest.MonkeyPatch, source: str) -> None:
    betterlite.request_timeout_explicitly_set = False
    if source == "environment":
        betterlite.request_timeout = DEFAULT_TIMEOUT
        monkeypatch.setenv("REQUEST_TIMEOUT", str(GLOBAL_DEADLINE))
    else:
        monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
        betterlite.request_timeout = GLOBAL_DEADLINE
    inherited, explicit = asyncio.run(stream_deadlines())
    assert inherited == pytest.approx(7, abs=1)
    assert explicit == pytest.approx(GLOBAL_DEADLINE, abs=1)


def test_build_provider_fallback(provider: CompletionServer) -> None:
    entry = deployment(provider.url, BROKEN_MODEL, GOOD_KEY, 1)
    router = Router(
        [entry], num_retries=0, default_litellm_params={"fallbacks": [f"openai/{GOOD_MODEL}"]},
    )
    answer = asyncio.run(router.acompletion("group", PROMPT))
    assert reply(answer).model == GOOD_MODEL
    assert [call["body"].get("model") for call in provider.calls] == [BROKEN_MODEL, GOOD_MODEL]


def test_build_null_tool_choice(tool_server: EndpointServer) -> None:
    entry = deployment(f"{tool_server.url}/v1", GOOD_MODEL, GOOD_KEY, 1)
    params = JSON_OBJECT.validate_python(entry["litellm_params"])
    entry["litellm_params"] = {**params, "tools": DEPLOYMENT_TOOLS, "tool_choice": None}
    router = Router([entry], num_retries=0, default_litellm_params={"tool_choice": "auto"})
    _ = router.completion("group", PROMPT)
    (sent,) = tool_server.calls
    body = JSON_OBJECT.validate_json(sent["body"])
    assert body["tools"] == DEPLOYMENT_TOOLS
    assert body["tool_choice"] == "auto"


def test_build_mock_batch(tool_server: EndpointServer) -> None:
    entry = deployment(f"{tool_server.url}/v1", GOOD_MODEL, GOOD_KEY, 1)
    router = Router([entry], num_retries=0, default_litellm_params={
        "mock_response": ValueError("failed mock"),
    })
    pending = router.abatch_completion_one_model_multiple_requests("group", [PROMPT, PROMPT])
    answers = asyncio.run(pending)
    assert [type(answer) for answer in answers] == [InternalServerError, InternalServerError]
    assert all("failed mock" in str(answer) for answer in answers)
    assert not tool_server.calls


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize(
    ("failure", "group"), [(False, "unknown"), (True, "unknown"), (True, "group")],
)
def test_build_mock_selects_first(
    tool_server: EndpointServer, group: Literal["unknown", "group"], *,
    asynchronous: bool, failure: bool,
) -> None:
    entry = deployment(f"{tool_server.url}/v1", GOOD_MODEL, GOOD_KEY, 1)
    mock = ValueError("failed mock") if failure else ModelResponseStream(
        choices=[{"delta": {"content": "hello"}}],
    )
    router = Router([entry], num_retries=0, default_litellm_params={"mock_response": mock})
    error, status = (BadRequestError, 400) if group == "unknown" else (InternalServerError, 500)
    if asynchronous:
        with pytest.raises(error) as caught:
            _ = asyncio.run(router.acompletion(group, PROMPT, stream=True))
    else:
        with pytest.raises(error) as caught:
            _ = router.completion(group, PROMPT, stream=True)
    assert caught.value.status_code == status
    assert not tool_server.calls


class ReferenceMockReply(Protocol):
    def __init__(self, *, model: str, choices: list[dict[str, JsonValue]]) -> None: ...
    def model_dump_json(self) -> str: ...


class ReferenceMockResponse(Protocol):
    @property
    def object(self) -> str: ...


class ReferenceMockRouter(Protocol):
    def __init__(
        self, model_list: list[dict[str, JsonValue]], *,
        default_litellm_params: dict[str, ReferenceMockReply],
    ) -> None: ...

    @overload
    def completion(
        self, model: str, messages: list[dict[str, str]], *, stream: Literal[True],
    ) -> Iterator[ReferenceMockReply]: ...

    @overload
    def completion(
        self, model: str, messages: list[dict[str, str]], *, stream: Literal[False],
    ) -> ReferenceMockResponse: ...

    def discard(self) -> None: ...


class ReferenceMocks(Protocol):
    ModelResponseStream: type[ReferenceMockReply]
    Router: type[ReferenceMockRouter]


@pytest.mark.parametrize("asynchronous", [False, True])
def test_build_mock_defaults(tool_server: EndpointServer, *, asynchronous: bool) -> None:
    reference: ReferenceMocks = importlib.import_module("litellm")
    choices: list[dict[str, JsonValue]] = [{"delta": {"content": "hello"}}]
    mock = ModelResponseStream(model="mock", choices=choices)
    entry = deployment(f"{tool_server.url}/v1", GOOD_MODEL, GOOD_KEY, 1)
    router = Router([entry], num_retries=0, default_litellm_params={"mock_response": mock})
    upstream = reference.Router([entry], default_litellm_params={
        "mock_response": reference.ModelResponseStream(model="mock", choices=choices),
    })
    messages = [{"role": "user", "content": "hi"}]
    try:
        if asynchronous:
            outcome = asyncio.run(router.acompletion("group", PROMPT, stream=True))
            chunks = asyncio.run(drain(stream_of(outcome)))
            plain = reply(asyncio.run(router.acompletion("group", PROMPT)))
        else:
            chunks = list(stream_of(router.completion("group", PROMPT, stream=True)))
            plain = reply(router.completion("group", PROMPT))
        ref_chunks = [
            chunk_from_wire(CHUNK.validate_json(chunk.model_dump_json()), first=index == 0)
            for index, chunk in enumerate(upstream.completion("group", messages, stream=True))
        ]
        ref_plain = upstream.completion("group", messages, stream=False)
        assert plain.object == ref_plain.object == "chat.completion"
    finally:
        upstream.discard()
    first, last = chunks
    ref_first, ref_last = ref_chunks
    assert first.choices[0].delta.content == ref_first.choices[0].delta.content == "hello"
    assert last.choices[0].finish_reason == ref_last.choices[0].finish_reason == "stop"
    assert all(chunk.model == f"openai/{GOOD_MODEL}" for chunk in chunks)
    assert not tool_server.calls


def test_build_priced_orgs() -> None:
    entry: dict[str, JsonValue] = {
        "model_name": "priced",
        "litellm_params": {
            "model": GOOD_MODEL, "organization": ["x", "y"], "input_cost_per_token": 0.007,
        },
        "model_info": {"id": "priced-organizations"},
    }
    reference = REFERENCE.Router([entry])
    try:
        router = Router([entry])
        first, second = router.model_list
        assert "cache_read_input_token_cost" not in first["model_info"]
        assert second["model_info"]["cache_read_input_token_cost"] is not None
        assert second["model_info"]["input_cost_per_token_priority"] is not None
        assert router.model_list == reference.model_list
    finally:
        reference.discard()


def test_build_openrouter() -> None:
    sets: ReferenceSets = importlib.import_module("litellm")
    backend, stripped = "openrouter/tenant/llm-test", "tenant/llm-test"
    entry: dict[str, JsonValue] = {
        "model_name": "tenant", "litellm_params": {"model": backend},
        "model_info": {"id": "openrouter/tenant/replica-test", "litellm_provider": "openrouter"},
    }
    reference = REFERENCE.Router([entry])
    try:
        Router([entry])
        assert stripped in betterlite.openrouter_models & sets.openrouter_models
    finally:
        reference.discard()
        for models in (betterlite.openrouter_models, sets.openrouter_models):
            models.difference_update((backend, stripped, "tenant/replica-test"))
