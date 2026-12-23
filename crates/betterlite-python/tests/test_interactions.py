import asyncio
import importlib
import inspect
from collections.abc import AsyncIterator, Awaitable, Callable, Iterator
from typing import Final, Protocol, TypeAlias

import pytest
from interactions_server import PATH, Server
from pydantic import JsonValue

from betterlite import interactions as api
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._interactions.stream import InteractionsStream
from betterlite._native import NativeInteractionsError
from betterlite.exceptions import BadRequestError
from betterlite.types.utils.base import ResponseObject

MODEL: Final = "gemini/gemini-2.5-flash"


class Reply(Protocol):
    def model_dump(self) -> dict[str, JsonValue]: ...
    def __iter__(self) -> Iterator["Reply"]: ...
    def __aiter__(self) -> AsyncIterator["Reply"]: ...


class Reference(Protocol):
    def __getattr__(self, name: str) -> Callable[..., Reply]: ...


class AsyncReference(Protocol):
    def __getattr__(self, name: str) -> Callable[..., Awaitable[Reply]]: ...


REF: Reference = importlib.import_module("litellm.interactions")
ASYNC: AsyncReference = importlib.import_module("litellm.interactions")
Answer: TypeAlias = ResponseObject | InteractionsStream


def parameters(call: Callable[..., Awaitable[Answer] | Answer | Reply]) -> list[inspect.Parameter]:
    signature = inspect.signature(call)
    return [param.replace(annotation=None) for param in signature.parameters.values()]


def test_signature() -> None:
    assert set(api.__all__) == {
        "create", "get", "delete", "cancel", "acreate", "aget", "adelete", "acancel",
    }
    assert parameters(api.create) == parameters(REF.create)
    assert parameters(api.acreate) == parameters(REF.acreate)
    assert parameters(api.get) == parameters(REF.get)
    assert parameters(api.aget) == parameters(REF.aget)
    assert parameters(api.delete) == parameters(REF.delete)
    assert parameters(api.adelete) == parameters(REF.adelete)
    assert parameters(api.cancel) == parameters(REF.cancel)
    assert parameters(api.acancel) == parameters(REF.acancel)


def dumped(answer: Answer | Awaitable[Answer]) -> dict[str, JsonValue]:
    match answer:
        case ResponseObject():
            return answer.model_dump()
        case object():
            raise AssertionError("expected an interaction")


def test_create_get_delete_cancel() -> None:
    with Server() as server:
        args = {"api_base": server.url, "api_key": "test-key"}
        headers = {"x-test": "sent"}
        ours = api.create(MODEL, None, "Hello", store=False, extra_headers=headers, **args)
        expected = REF.create(MODEL, None, "Hello", store=False, extra_headers=headers, **args)
        assert dumped(ours) == expected.model_dump()
        assert dumped(api.get("i1", headers, **args)) == REF.get("i1", headers, **args).model_dump()
        assert dumped(api.cancel("i1", **args)) == REF.cancel("i1", **args).model_dump()
        assert dumped(api.delete("i1", **args)) == REF.delete("i1", **args).model_dump()
        assert server.calls[::2] == server.calls[1::2]
        assert [call[:2] for call in server.calls[::2]] == [
            ("POST", PATH), ("GET", f"{PATH}/i1"), ("POST", f"{PATH}/i1:cancel"),
            ("DELETE", f"{PATH}/i1"),
        ]


async def run_async(url: str) -> None:
    args = {"api_base": url, "api_key": "test-key"}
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
        api.get("i1", aget_interaction=True, **args),
        api.cancel("i1", acancel_interaction=True, **args),
        api.delete("i1", adelete_interaction=True, **args),
    ):
        assert inspect.iscoroutine(pending)
        assert dumped(await pending)["id"] == "i1"


def test_async_coroutine() -> None:
    with Server() as server:
        asyncio.run(run_async(server.url))
        assert server.calls[:8:2] == server.calls[1:8:2]
        result = api.get("i1", api_base=server.url, api_key="test-key", aget_interaction=1)
        assert dumped(result)["id"] == "i1"


async def async_stream(url: str) -> None:
    args = {"api_base": url, "api_key": "test-key"}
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


def test_stream() -> None:
    with Server() as server:
        args = {"api_base": server.url, "api_key": "test-key"}
        ours = api.create(MODEL, input="Hi", stream=True, **args)
        expected = REF.create(MODEL, input="Hi", stream=True, **args)
        match ours:
            case InteractionsStream():
                events = [item.model_dump() for item in ours]
                assert events
                assert events == [item.model_dump() for item in expected]
                ours.close()
                assert next(ours, None) is None
            case object():
                raise AssertionError("expected a stream")
        asyncio.run(async_stream(server.url))
        assert server.calls[::2] == server.calls[1::2]


def test_error_and_client() -> None:
    with Server() as server, pytest.raises(BadRequestError) as raised:
        api.create(MODEL, input="Hi", api_key="bad-key", api_base=server.url)
    assert NativeInteractionsError is type(raised.value.__cause__)
    with pytest.raises(UnsupportedCallArgument):
        api.get("i1", client="custom")
    with pytest.raises(UnsupportedCallArgument):
        api.create(shared_session="custom")
