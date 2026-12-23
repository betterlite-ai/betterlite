import asyncio
import importlib
import inspect
from collections.abc import AsyncIterator, Awaitable, Generator, Iterator
from contextlib import contextmanager
from http import HTTPStatus
from inspect import signature
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, TypeVar

import pytest
from interactions_server import BODY, PATH, Server
from pydantic import JsonValue
from responses_server import GOOD_KEY, RESPONSES_PATH, ResponsesServer, header_of
from typing_extensions import override

import betterlite
from betterlite import interactions as api
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._endpoints import CallValue
from betterlite._endpoints.proxy import ProxyAuthProvider
from betterlite._interactions.runner import VertexSettings, current_settings, prepare, session
from betterlite._interactions.stream import InteractionsStream
from betterlite._native import NativeInteractionsError
from betterlite.exceptions import BadRequestError, NotFoundError
from betterlite.interactions import get as retrieve
from betterlite.types.utils.base import ResponseObject

MODEL: Final = "gemini/gemini-2.5-flash"


class Endpoint(TypedDict):
    api_base: str
    api_key: str


class Reply(Protocol):
    def model_dump(self) -> dict[str, JsonValue]: ...
    def __iter__(self) -> Iterator["Reply"]: ...
    def __aiter__(self) -> AsyncIterator["Reply"]: ...


ResultT_co = TypeVar("ResultT_co", covariant=True)


class ReferenceCall(Protocol[ResultT_co]):
    def __call__(self, *args: CallValue, **kwargs: CallValue) -> ResultT_co: ...


class Reference(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall[Reply]: ...


class AsyncReference(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall[Awaitable[Reply]]: ...


REF: Reference = importlib.import_module("litellm.interactions")
ASYNC: AsyncReference = importlib.import_module("litellm.interactions")
Answer: TypeAlias = ResponseObject | InteractionsStream
Action: TypeAlias = Literal["create", "get", "delete", "cancel"]


def parameters(spec: inspect.Signature) -> list[inspect.Parameter]:
    params = spec.parameters.values()
    return [param.replace(annotation=None) for param in params]


def test_signature() -> None:
    assert set(api.__all__) == {
        "create", "get", "delete", "cancel", "acreate", "aget", "adelete", "acancel",
    }
    assert parameters(signature(api.create)) == parameters(signature(REF.create))
    assert parameters(signature(api.acreate)) == parameters(signature(REF.acreate))
    assert parameters(signature(api.get)) == parameters(signature(REF.get))
    assert parameters(signature(api.aget)) == parameters(signature(REF.aget))
    assert parameters(signature(api.delete)) == parameters(signature(REF.delete))
    assert parameters(signature(api.adelete)) == parameters(signature(REF.adelete))
    assert parameters(signature(api.cancel)) == parameters(signature(REF.cancel))
    assert parameters(signature(api.acancel)) == parameters(signature(REF.acancel))


def dumped(answer: Answer | Awaitable[Answer]) -> dict[str, JsonValue]:
    match answer:
        case ResponseObject():
            return answer.model_dump()
        case object():
            raise AssertionError("expected an interaction")


def test_create_get_delete_cancel() -> None:
    with Server() as server:
        args: Endpoint = {"api_base": server.url, "api_key": "test-key"}
        headers = {"x-test": "sent"}
        ours = api.create(MODEL, None, "Hello", store=False, extra_headers=headers, **args)
        expected = REF.create(MODEL, None, "Hello", store=False, extra_headers=headers, **args)
        assert dumped(ours) == expected.model_dump()
        reference = REF.get
        fetched = retrieve("i1", headers, **args)
        assert dumped(fetched) == reference("i1", headers, **args).model_dump()
        assert dumped(api.cancel("i1", **args)) == REF.cancel("i1", **args).model_dump()
        assert dumped(api.delete("i1", **args)) == REF.delete("i1", **args).model_dump()
        assert server.calls[::2] == server.calls[1::2]
        assert [(method, path) for method, path, _body, _header in server.calls[::2]] == [
            ("POST", PATH), ("GET", f"{PATH}/i1"), ("POST", f"{PATH}/i1:cancel"),
            ("DELETE", f"{PATH}/i1"),
        ]


async def run_async(url: str) -> None:
    args: Endpoint = {"api_base": url, "api_key": "test-key"}
    created = await api.acreate(agent="research", input="Hi", **args)
    expected = await ASYNC.acreate(agent="research", input="Hi", **args)
    assert dumped(created) == expected.model_dump()
    assert dumped(await api.aget("i1", **args)) == (await ASYNC.aget("i1", **args)).model_dump()
    expected = await ASYNC.acancel("i1", **args)
    assert dumped(await api.acancel("i1", **args)) == expected.model_dump()
    expected = await ASYNC.adelete("i1", **args)
    assert dumped(await api.adelete("i1", **args)) == expected.model_dump()
    for pending in (
        api.create(MODEL, input="Hi", acreate_interaction=True, **args),
        retrieve("i1", aget_interaction=True, **args),
        api.cancel("i1", acancel_interaction=True, **args),
        api.delete("i1", adelete_interaction=True, **args),
    ):
        match pending:
            case ResponseObject() | InteractionsStream():
                raise AssertionError("expected a coroutine")
            case Awaitable():
                # Keep the result type before iscoroutine narrows its argument.
                returned = pending
                assert inspect.iscoroutine(pending)
                assert dumped(await returned)["id"] == "i1"


def test_async_coroutine() -> None:
    with Server() as server:
        asyncio.run(run_async(server.url))
        assert server.calls[:8:2] == server.calls[1:8:2]
        result = retrieve("i1", api_base=server.url, api_key="test-key", aget_interaction=1)
        assert dumped(result)["id"] == "i1"


async def async_stream(url: str) -> None:
    args: Endpoint = {"api_base": url, "api_key": "test-key"}
    ours = await api.acreate(MODEL, input="Hi", stream=True, **args)
    expected = await ASYNC.acreate(MODEL, input="Hi", stream=True, **args)
    match ours:
        case InteractionsStream():
            assert [item.model_dump() async for item in ours] == [
                item.model_dump() async for item in expected
            ]
            await ours.aclose()
            assert await anext(ours, None) is None
        case ResponseObject():
            raise AssertionError("expected an async stream")


def open_stream(model: str, args: Endpoint) -> InteractionsStream:
    match api.create(model, input="Hi", stream=True, **args):
        case InteractionsStream() as stream:
            return stream
        case object():
            raise AssertionError("expected a stream")


def test_stream() -> None:
    with Server() as server:
        args: Endpoint = {"api_base": server.url, "api_key": "test-key"}
        ours = open_stream(MODEL, args)
        expected = REF.create(MODEL, input="Hi", stream=True, **args)
        events = [item.model_dump() for item in ours]
        assert events
        assert events == [item.model_dump() for item in expected]
        ours.close()
        assert next(ours, None) is None
        asyncio.run(async_stream(server.url))
        assert server.calls[::2] == server.calls[1::2]


def check_bad_request(error: BadRequestError) -> None:
    match error.__cause__:
        case NativeInteractionsError():
            assert error.status_code == HTTPStatus.BAD_REQUEST
        case object():
            raise AssertionError("missing native cause")


def test_error_and_client() -> None:
    with Server() as server, pytest.raises(BadRequestError) as raised:
        dumped(api.create(MODEL, input="Hi", api_key="bad-key", api_base=server.url))
    check_bad_request(raised.value)
    with pytest.raises(UnsupportedCallArgument):
        dumped(retrieve("i1", client="custom"))
    with pytest.raises(UnsupportedCallArgument):
        dumped(api.create(shared_session="custom"))


class Proxy(ProxyAuthProvider):
    @override
    def get_auth_headers(self) -> dict[str, str]:
        return {"x-test": "proxy"}


def test_get_session_reuse() -> None:
    first = session('{"vertex_project":"first"}')
    assert session('{"vertex_project":"first"}') is first
    second = session('{"vertex_project":"second"}')
    assert second is not first
    assert session('{"vertex_project":"first"}') is not first


class Runner(Protocol):
    def __getattr__(self, name: str) -> VertexSettings: ...


@contextmanager
def saved_settings() -> Generator[VertexSettings, None, None]:
    runner: Runner = importlib.import_module("betterlite._interactions.runner")
    module = runner.betterlite
    old_key, old_base = betterlite.api_key, betterlite.api_base
    old_openai, old_proxy = betterlite.openai_key, betterlite.proxy_auth
    old_project, old_location = betterlite.vertex_project, betterlite.vertex_location
    previous = current_settings()
    try:
        yield module
    finally:
        betterlite.api_key, betterlite.api_base = old_key, old_base
        betterlite.openai_key, betterlite.proxy_auth = old_openai, old_proxy
        betterlite.vertex_project, betterlite.vertex_location = old_project, old_location
        if "vertex_credentials" in previous:
            module.vertex_credentials = previous["vertex_credentials"]
        elif "vertex_credentials" in current_settings():
            del module.vertex_credentials


def test_create_vertex_settings() -> None:
    with saved_settings() as module:
        betterlite.vertex_project = "project"
        betterlite.vertex_location = "global"
        module.vertex_credentials = "first.json"
        text, _payload = prepare({}, None, {})
        settings = BODY.validate_json(text)
        assert settings["vertex_project"] == "project"
        assert settings["vertex_location"] == "global"
        assert settings["vertex_credentials"] == "first.json"
        first = session(text)
        module.vertex_credentials = "other.json"
        updated, _payload = prepare({}, None, {})
        assert session(updated) is not first
        module.vertex_credentials = None
        assert current_settings()["vertex_credentials"] is None
        del module.vertex_credentials
        remaining = current_settings()
        assert "vertex_credentials" not in remaining
        assert remaining["vertex_project"] == "project"
        assert remaining["vertex_location"] == "global"


def test_create_settings() -> None:
    with saved_settings(), Server() as server:
        betterlite.api_base = server.url
        betterlite.api_key = "bad-key"
        with pytest.raises(BadRequestError):
            dumped(api.create(MODEL, input="first"))
        betterlite.api_key = "test-key"
        betterlite.proxy_auth = Proxy()
        result = api.create(MODEL, input="second", litellm_logging_obj=b"dropped")
        assert dumped(result)["id"] == "i1"
        assert server.calls[-1][2]["input"] == "second"
        assert server.calls[-1][3] == "proxy"


def test_create_responses() -> None:
    with ResponsesServer() as server:
        args: Endpoint = {"api_key": GOOD_KEY, "api_base": server.url}
        result = dumped(api.create("openai/gpt-4o", input="Hi", **args))
        assert result["object"] == "interaction"
        assert result["status"] == "completed"
        assert server.calls[0]["path"] == RESPONSES_PATH
        assert server.calls[0]["body"]["model"] == "gpt-4o"
        events = [event["event_type"] for event in open_stream("openai/gpt-4o", args)]
        assert "interaction.completed" in events


def test_create_responses_key() -> None:
    with saved_settings(), ResponsesServer() as server:
        betterlite.api_key = None
        betterlite.openai_key = GOOD_KEY
        result = dumped(api.create("openai/gpt-4o", input="Hi", api_base=server.url))
        assert result["status"] == "completed"
        assert header_of(server.calls[0], "Authorization") == f"Bearer {GOOD_KEY}"


def test_stream_bridge_error() -> None:
    with Server() as server:
        args: Endpoint = {"api_key": "custom-prefix-42", "api_base": f"{server.url}/v1"}
        stream = open_stream("openai/gpt-4o", args)
        with pytest.raises(BadRequestError, match="bad input for REDACTED") as raised:
            next(stream)
        check_bad_request(raised.value)
        assert args["api_key"] not in str(raised.value)
        assert args["api_key"] not in str(raised.value.__cause__)
        assert next(stream, None) is None


def test_stream_close_early() -> None:
    with Server() as server:
        stream = open_stream(MODEL, {"api_base": server.url, "api_key": "test-key"})
        stream.close()
        stream.close()
        assert next(stream, None) is None


async def missing_model(url: str) -> None:
    result = await api.acreate(
        "openai/gpt-4o", input="Hi", stream=True, api_key=GOOD_KEY, api_base=url,
    )
    match result:
        case InteractionsStream() as stream:
            with pytest.raises(NotFoundError, match="does not exist") as raised:
                await anext(stream)
            assert raised.value.status_code == HTTPStatus.BAD_REQUEST
            match raised.value.__cause__:
                case NativeInteractionsError() as cause:
                    assert BODY.validate_json(str(cause))["type"] == "NotFoundError"
                case object():
                    raise AssertionError("missing native cause")
        case ResponseObject():
            raise AssertionError("expected a stream")


def test_stream_model_not_found() -> None:
    with Server() as server:
        asyncio.run(missing_model(f"{server.url}/missing/v1"))


async def waiting_call(url: str, action: Action) -> Answer:
    args: Endpoint = {"api_base": url, "api_key": "test-key"}
    headers = {"x-test": "wait"}
    match action:
        case "create":
            return await api.acreate(MODEL, input="Hi", extra_headers=headers, **args)
        case "get":
            return await api.aget("i1", headers, **args)
        case "delete":
            return await api.adelete("i1", headers, **args)
        case "cancel":
            return await api.acancel("i1", headers, **args)


async def while_waiting(server: Server, action: Action) -> None:
    pending = asyncio.create_task(waiting_call(server.url, action))
    waiting = await asyncio.to_thread(server.waiting.wait, 10)
    finished_early = pending.done()
    server.release.set()
    assert waiting
    assert not finished_early
    assert dumped(await pending)["id"] == "i1"
    with pytest.raises(BadRequestError) as raised:
        await api.acreate(MODEL, input="Hi", api_base=server.url, api_key="bad-key")
    check_bad_request(raised.value)


def test_async_get_and_error() -> None:
    actions: tuple[Action, ...] = ("create", "get", "delete", "cancel")
    for action in actions:
        with Server() as server:
            asyncio.run(while_waiting(server, action))
