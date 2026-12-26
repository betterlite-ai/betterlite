import asyncio
import importlib
import inspect
import io
import json
from contextlib import closing
from types import FunctionType, MethodType
from typing import Protocol

import pytest
from batch_server import BATCH_ID, BATCH_PATH, BatchServer, parameter_rows
from endpoint_server import GOOD_KEY, EndpointServer
from pydantic import JsonValue
from responses_server import DELTAS, GOOD_MODEL, RESPONSES_PATH, ResponsesServer
from test_containers_crud import CONTAINER_NAME, CONTAINERS_PATH, ContainerServer
from test_native_router_call import RouterServer
from vector_server import SEARCH_PATH, SEARCH_QUERY, STORE_ID, VectorServer, search_payload

from betterlite._completion.arguments import JSON_OBJECT, SessionLike
from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._router.calls import MessagesStream, native_errors
from betterlite._router.endpoint_table import BoundCall, answer_from, endpoint_request
from betterlite._router.endpoints import RouterEndpoints
from betterlite._tool_calls import TOOL_CALLS
from betterlite.batches._create_retrieve import LiteLLMBatch
from betterlite.exceptions import BadRequestError
from betterlite.types.containers.main import ContainerObject
from betterlite.types.llms.openai import OpenAIModerationResponse
from betterlite.types.utils import (
    EmbeddingResponse,
    ImageResponse,
    ModelResponse,
    TextCompletionResponse,
)


class RouterFactory(Protocol):
    def __call__(self, *, model_list: list[str]) -> SessionLike: ...


class Reference(Protocol):
    def __getattr__(self, name: str) -> RouterFactory: ...


LITELLM: Reference = importlib.import_module("litellm")


def router_for(base: str, model: str) -> RouterEndpoints:
    params: dict[str, JsonValue] = {
        "model": f"openai/{model}", "api_base": base, "api_key": GOOD_KEY,
    }
    entry: dict[str, JsonValue] = {
        "model_name": "public", "litellm_params": params, "model_info": {"id": "east"},
    }
    settings: dict[str, JsonValue] = {"model_list": [entry], "num_retries": 0}
    native = NativeRouter(json.dumps(settings), TOOL_CALLS)
    return RouterEndpoints(NativeRouterEndpoints(native))


def functions(owner: SessionLike) -> dict[str, FunctionType]:
    members: list[tuple[str, SessionLike]] = inspect.getmembers_static(owner)
    return {name: value for name, value in members if inspect.isfunction(value)}


def test_names_and_modes() -> None:
    factories = functions(LITELLM.Router(model_list=[]))
    expected = {
        name: inspect.iscoroutinefunction(method)
        for name, method in factories.items()
        if "factory_function.<locals>" in method.__qualname__
        and name not in {"anthropic_messages", "aanthropic_messages"}
    }
    router = RouterEndpoints(NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS)))
    methods: list[tuple[str, MethodType]] = inspect.getmembers(router, inspect.ismethod)
    actual: dict[str, bool] = {}
    aliases = {"amoderation": "moderation", "afile_list": "alist_files"}
    assistants = {
        "acreate_assistants", "adelete_assistant", "aget_assistants", "acreate_thread",
        "aget_thread", "a_add_message", "aget_messages", "arun_thread",
    }
    for name, method in methods:
        match method.__self__:
            case BoundCall() as bound:
                actual[name] = inspect.iscoroutinefunction(method)
                assert bound.name == name
                if name in assistants:
                    assert bound.call_type == "assistants"
                elif name in aliases:
                    assert bound.call_type == aliases[name]
                else:
                    assert bound.call_type == name
            case object():
                continue
    assert actual == expected


def test_names_signatures() -> None:
    methods = functions(LITELLM.Router)
    actual = functions(RouterEndpoints)
    names = {
        "embedding", "aembedding", "image_generation", "aimage_generation", "atranscription",
        "aspeech", "arerank", "text_completion", "atext_completion", "aadapter_completion",
        "abatch_completion", "acreate_file", "avector_store_create", "acreate_batch",
        "aretrieve_batch", "acancel_batch", "alist_batches",
    }
    assert {name for name in actual if not name.startswith("_")} == names
    for name in names:
        asynchronous = inspect.iscoroutinefunction(methods[name])
        assert inspect.iscoroutinefunction(actual[name]) == asynchronous
        assert parameter_rows(inspect.signature(actual[name])) == parameter_rows(
            inspect.signature(methods[name]),
        )


def test_names_arguments() -> None:
    file = io.BytesIO(b"\x00\xff")
    body = endpoint_request({"file": file, "timeout": "1.5", "stream": False})
    assert JSON_OBJECT.validate_json(body) == {
        "file": "AP8=", "_file_encoding": "base64", "timeout": 1.5, "stream": False,
    }


def test_calls_media() -> None:
    with closing(EndpointServer()) as server:
        base = f"{server.url}/v1"
        embeddings = router_for(base, "text-embedding-3-small")
        moderation = router_for(base, "omni-moderation-latest")
        pending = embeddings.aembedding("public", ["hello"], extra_body={"foo": "bar"})
        match asyncio.run(pending):
            case EmbeddingResponse() as embedding:
                assert embedding.model == "text-embedding-3-small"
                hidden = embedding._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5930
                assert hidden["api_base"] == base
                assert hidden["model_id"] == "east"
                assert "additional_headers" in hidden
            case object():
                pytest.fail("expected an embedding response")
        match asyncio.run(moderation.amoderation(model="public", input="hello")):
            case OpenAIModerationResponse() as decision:
                assert decision.results[0].flagged is False
            case object():
                pytest.fail("expected a moderation response")
        embed, moderate = server.calls
        assert embed["path"] == "/v1/embeddings"
        payload = JSON_OBJECT.validate_json(embed["body"])
        assert payload["input"] == ["hello"]
        assert payload["foo"] == "bar"
        assert moderate["path"] == "/v1/moderations"
        assert JSON_OBJECT.validate_json(moderate["body"])["model"] == "omni-moderation-latest"


def test_calls_images() -> None:
    with closing(EndpointServer()) as server:
        generator = router_for(f"{server.url}/v1", "dall-e-3")
        editor = router_for(f"{server.url}/v1", "dall-e-2")
        generated = generator.image_generation("a cat", "public")
        edited = asyncio.run(editor.aimage_edit(model="public", image=b"png", prompt="a cat"))
        match generated, edited:
            case ImageResponse() as image, ImageResponse() as edit:
                assert image.data[0].url == "https://example.test/generated.png"
                assert edit.data[0].url == "https://example.test/edited.png"
            case object():
                pytest.fail("expected image responses for both operations")
        creation, change = server.calls
        assert creation["path"] == "/v1/images/generations"
        assert JSON_OBJECT.validate_json(creation["body"])["prompt"] == "a cat"
        assert change["path"] == "/v1/images/edits"
        assert b"png" in change["body"]


def test_calls_retrieve_batch() -> None:
    with BatchServer() as server:
        router = router_for(server.url, "gpt-4o")
        result = asyncio.run(router.aretrieve_batch("public", batch_id=BATCH_ID))
        match result:
            case LiteLLMBatch():
                assert result.id == BATCH_ID
            case object():
                pytest.fail("expected a batch")
        (call,) = server.calls
        assert call["path"] == f"{BATCH_PATH}/{BATCH_ID}"


@pytest.mark.parametrize("kind", ["unknown_endpoint", "aocr", "aspeech", "get_interaction"])
def test_calls_unknown(kind: str) -> None:
    native = NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS))
    with pytest.raises(ValueError, match=kind), native_errors():
        native.call(kind, '{"model":"m","input":"hi"}')


def test_calls_async_unknown() -> None:
    router = RouterEndpoints(NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS)))
    with pytest.raises(ValueError, match="aocr"):
        asyncio.run(router.aocr(model="public"))


def test_calls_text() -> None:
    with closing(EndpointServer()) as server:
        router = router_for(f"{server.url}/v1", "gpt-3.5-turbo-instruct")
        for result in (
            router.text_completion("public", "hello"),
            asyncio.run(router.atext_completion("public", "hello")),
        ):
            match result:
                case TextCompletionResponse():
                    assert result.choices[0].text == "hello"
                case object():
                    pytest.fail("expected a text completion")
        assert [call["path"] for call in server.calls] == ["/v1/completions"] * 2


def test_calls_vector_search() -> None:
    with VectorServer() as server:
        router = router_for(server.url, "gpt-4o")
        limit = 4
        results = (
            asyncio.run(router.avector_store_search(
                model="public", vector_store_id=STORE_ID, query=SEARCH_QUERY,
            )),
            router.vector_store_search(
                model="public", vector_store_id=STORE_ID, query=SEARCH_QUERY, max_num_results=limit,
            ),
        )
        for result in results:
            match result:
                case dict():
                    assert set(result) == {"object", "search_query", "data"}
                    assert result["data"] == search_payload()["data"]
                case object():
                    pytest.fail("expected vector search data")
        first, second = server.calls
        assert second["body"]["max_num_results"] == limit
        for call in (first, second):
            assert call["path"] == SEARCH_PATH
            assert call["body"]["query"] == SEARCH_QUERY
            assert "api_key" not in call["body"]
            assert "litellm_metadata" not in call["body"]


async def read_events(router: RouterEndpoints) -> list[str]:
    stream = await router.aresponses(model="public", input="hi", stream=True)
    events: list[str] = []
    match stream:
        case MessagesStream():
            async for chunk in stream:
                match JSON_OBJECT.validate_json(chunk).get("delta"):
                    case str() as delta:
                        events.append(delta)
                    case None | list() | dict() | bool() | int() | float():
                        continue
            await stream.aclose()
        case object():
            pytest.fail("expected a stream")
    return events


def test_calls_response_stream() -> None:
    with ResponsesServer() as server:
        assert asyncio.run(read_events(router_for(server.url, GOOD_MODEL))) == list(DELTAS)
        (call,) = server.calls
        assert call["path"] == RESPONSES_PATH


def test_calls_hidden_params() -> None:
    fields: dict[str, JsonValue] = {
        "id": "cntr_1", "object": "container", "created_at": 1, "status": "active",
        "_hidden_params": {"model_id": "east"},
    }
    result = answer_from("acreate_container", json.dumps(fields))
    match result:
        case ContainerObject():
            hidden = result._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L2159
            assert hidden == {"model_id": "east"}
            assert "_hidden_params" not in JSON_OBJECT.validate_json(result.model_dump_json())
        case object():
            pytest.fail("expected a container with private routing metadata")


@pytest.mark.parametrize(
    "kind", ["avideo_content", "aretrieve_container_file_content", "allm_passthrough_route"],
)
def test_calls_bytes(kind: str) -> None:
    content = b"\x00\xff"
    assert answer_from(kind, content) is content


def test_calls_container() -> None:
    with closing(ContainerServer()) as server:
        router = router_for(f"{server.url}/v1", GOOD_MODEL)
        result = asyncio.run(router.acreate_container(model="public", name=CONTAINER_NAME))
        (call,) = server.calls
        assert call["path"] == CONTAINERS_PATH
        sent = JSON_OBJECT.validate_json(call["body"])
        assert sent["name"] == CONTAINER_NAME
        match result:
            case ContainerObject():
                assert result.name == sent["name"]
            case object():
                pytest.fail("expected a container")


def test_calls_batch_groups() -> None:
    with RouterServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        results = asyncio.run(router.abatch_completion(
            ["public"], [
                [{"role": "user", "content": "first"}],
                [{"role": "user", "content": "fail"}],
            ],
        ))
        match results:
            case [[ModelResponse() as answer], [BadRequestError()]]:
                assert answer.choices[0].message.content == "first"
            case object():
                pytest.fail("expected one successful group and one failed group")
