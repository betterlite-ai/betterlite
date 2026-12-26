import asyncio
import importlib
import inspect
import io
import json
from contextlib import closing
from types import FunctionType, MethodType

import pytest
from batch_server import BATCH_ID, BATCH_PATH, BatchServer
from endpoint_server import GOOD_KEY, EndpointServer
from responses_server import DELTAS, GOOD_MODEL, RESPONSES_PATH, ResponsesServer
from test_containers_crud import CONTAINER_NAME, CONTAINERS_PATH, ContainerServer
from test_native_router_call import RouterServer
from vector_server import SEARCH_PATH, SEARCH_QUERY, STORE_ID, VectorServer, search_payload

from betterlite._completion.arguments import JSON_OBJECT
from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._router.calls import MessagesStream, native_errors
from betterlite._router.endpoint_table import BoundCall, answer_from, endpoint_request
from betterlite._router.endpoints import RouterEndpoints
from betterlite._tool_calls import TOOL_CALLS
from betterlite.batches._create_retrieve import LiteLLMBatch
from betterlite.types.containers.main import ContainerObject
from betterlite.types.llms.openai import OpenAIModerationResponse
from betterlite.types.utils import (
    EmbeddingResponse,
    ImageResponse,
    ModelResponse,
    TextCompletionResponse,
)


def router_for(base: str, model: str) -> RouterEndpoints:
    params = {"model": f"openai/{model}", "api_base": base, "api_key": GOOD_KEY}
    entry = {"model_name": "public", "litellm_params": params, "model_info": {"id": "east"}}
    settings = json.dumps({"model_list": [entry], "num_retries": 0})
    return RouterEndpoints(NativeRouterEndpoints(NativeRouter(settings, TOOL_CALLS)))


def test_names_and_modes() -> None:
    reference = importlib.import_module("litellm").Router(model_list=[])
    factories: list[tuple[str, FunctionType]] = inspect.getmembers_static(
        reference, inspect.isfunction,
    )
    expected = {
        name: inspect.iscoroutinefunction(method)
        for name, method in factories
        if "factory_function.<locals>" in method.__qualname__
        and name not in {"anthropic_messages", "aanthropic_messages"}
    }
    router = RouterEndpoints(NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS)))
    methods: list[tuple[str, MethodType]] = inspect.getmembers(router, inspect.ismethod)
    calls = {
        name: method for name, method in methods
        if method.__func__ in (BoundCall.sync, BoundCall.acall)
    }
    assert {name: inspect.iscoroutinefunction(call) for name, call in calls.items()} == expected
    for name, call in calls.items():
        bound: BoundCall = call.__self__
        aliases = {"amoderation": "moderation", "afile_list": "alist_files"}
        if name in {
            "acreate_assistants", "adelete_assistant", "aget_assistants", "acreate_thread",
            "aget_thread", "a_add_message", "aget_messages", "arun_thread",
        }:
            assert bound.call_type == "assistants"
            assert bound.name == name
        else:
            assert bound.call_type == (aliases[name] if name in aliases else name)


def test_names_signatures() -> None:
    reference = importlib.import_module("litellm").Router
    methods: dict[str, FunctionType] = dict(inspect.getmembers(reference, inspect.isfunction))
    actual: dict[str, FunctionType] = dict(inspect.getmembers(RouterEndpoints, inspect.isfunction))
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
        ours = inspect.signature(actual[name]).parameters.values()
        theirs = inspect.signature(methods[name]).parameters.values()
        assert [param.replace(annotation=inspect.Parameter.empty) for param in ours] == [
            param.replace(annotation=inspect.Parameter.empty) for param in theirs
        ]


def test_names_arguments() -> None:
    file = io.BytesIO(b"\x00\xff")
    body = endpoint_request({"file": file, "timeout": "1.5", "stream": False})
    assert JSON_OBJECT.validate_json(body) == {
        "file": "AP8=", "_file_encoding": "base64", "timeout": 1.5, "stream": False,
    }


def test_calls_embedding() -> None:
    with closing(EndpointServer()) as server:
        router = router_for(f"{server.url}/v1", "text-embedding-3-small")
        result = asyncio.run(router.aembedding("public", ["hello"]))
        assert type(result) is EmbeddingResponse
        assert result.model == "text-embedding-3-small"
        (call,) = server.calls
        assert call["path"] == "/v1/embeddings"
        assert JSON_OBJECT.validate_json(call["body"])["input"] == ["hello"]


def test_calls_image() -> None:
    with closing(EndpointServer()) as server:
        result = router_for(f"{server.url}/v1", "dall-e-3").image_generation("a cat", "public")
        assert type(result) is ImageResponse
        assert result.data[0].url == "https://example.test/generated.png"
        (call,) = server.calls
        assert call["path"] == "/v1/images/generations"
        assert JSON_OBJECT.validate_json(call["body"])["prompt"] == "a cat"


def test_calls_moderation() -> None:
    with closing(EndpointServer()) as server:
        router = router_for(f"{server.url}/v1", "omni-moderation-latest")
        result = asyncio.run(router.amoderation(model="public", input="hello"))
        assert type(result) is OpenAIModerationResponse
        assert result.results[0].flagged is False
        (call,) = server.calls
        assert call["path"] == "/v1/moderations"
        assert JSON_OBJECT.validate_json(call["body"])["model"] == "omni-moderation-latest"


def test_calls_retrieve_batch() -> None:
    with BatchServer() as server:
        router = router_for(server.url, "gpt-4o")
        result = asyncio.run(router.aretrieve_batch("public", batch_id=BATCH_ID))
        assert type(result) is LiteLLMBatch
        assert result.id == BATCH_ID
        (call,) = server.calls
        assert call["path"] == f"{BATCH_PATH}/{BATCH_ID}"


def test_calls_vector_search() -> None:
    with VectorServer() as server:
        router = router_for(server.url, "gpt-4o")
        result = asyncio.run(router.avector_store_search(
            model="public", vector_store_id=STORE_ID, query=SEARCH_QUERY,
        ))
        assert type(result) is dict
        assert result["data"] == search_payload()["data"]
        (call,) = server.calls
        assert call["path"] == SEARCH_PATH
        assert call["body"]["query"] == SEARCH_QUERY


@pytest.mark.parametrize("kind", ["unknown_endpoint", "aocr", "aspeech", "get_interaction"])
def test_calls_unknown(kind: str) -> None:
    native = NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS))
    with pytest.raises(ValueError, match=kind), native_errors():
        native.call(kind, '{"model":"m","input":"hi"}')


def test_calls_text() -> None:
    with closing(EndpointServer()) as server:
        router = router_for(f"{server.url}/v1", "gpt-3.5-turbo-instruct")
        for result in (
            router.text_completion("public", "hello"),
            asyncio.run(router.atext_completion("public", "hello")),
        ):
            assert type(result) is TextCompletionResponse
            assert result.choices[0].text == "hello"
        assert [call["path"] for call in server.calls] == ["/v1/completions"] * 2


def test_calls_edit() -> None:
    with closing(EndpointServer()) as server:
        router = router_for(f"{server.url}/v1", "dall-e-2")
        result = asyncio.run(router.aimage_edit(model="public", image=b"png", prompt="a cat"))
        assert type(result) is ImageResponse
        assert result.data[0].url == "https://example.test/edited.png"
        (call,) = server.calls
        assert call["path"] == "/v1/images/edits"
        assert b"png" in call["body"]


def test_calls_sync_vector_search() -> None:
    with VectorServer() as server:
        router = router_for(server.url, "gpt-4o")
        limit = 4
        result = router.vector_store_search(
            model="public", vector_store_id=STORE_ID, query=SEARCH_QUERY, max_num_results=limit,
        )
        assert type(result) is dict
        assert result["data"] == search_payload()["data"]
        (call,) = server.calls
        assert call["path"] == SEARCH_PATH
        assert call["body"]["max_num_results"] == limit
        assert "api_key" not in call["body"]
        assert "litellm_metadata" not in call["body"]


async def read_events(router: RouterEndpoints) -> list[str]:
    stream = await router.aresponses(model="public", input="hi", stream=True)
    assert type(stream) is MessagesStream
    events: list[str] = []
    async for chunk in stream:
        event = JSON_OBJECT.validate_json(chunk)
        delta = event.get("delta")
        if type(delta) is str:
            events.append(delta)
    await stream.aclose()
    return events


def test_calls_response_stream() -> None:
    with ResponsesServer() as server:
        assert asyncio.run(read_events(router_for(server.url, GOOD_MODEL))) == list(DELTAS)
        (call,) = server.calls
        assert call["path"] == RESPONSES_PATH


def test_calls_hidden_params() -> None:
    raw = json.dumps({
        "id": "cntr_1", "object": "container", "created_at": 1, "status": "active",
        "_hidden_params": {"model_id": "east"},
    })
    result = answer_from("acreate_container", raw)
    assert type(result) is ContainerObject
    hidden = result._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L2159
    assert hidden == {"model_id": "east"}
    assert "_hidden_params" not in result.model_dump()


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
        assert type(result) is ContainerObject
        assert result.name == CONTAINER_NAME
        (call,) = server.calls
        assert call["path"] == CONTAINERS_PATH
        assert JSON_OBJECT.validate_json(call["body"])["name"] == CONTAINER_NAME


def test_calls_batch_groups() -> None:
    with RouterServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        first, failed = asyncio.run(router.abatch_completion(
            ["public"], [
                [{"role": "user", "content": "first"}],
                [{"role": "user", "content": "fail"}],
            ],
        ))
        assert type(first) is list
        assert type(failed) is list
        (answer,) = first
        (failure,) = failed
        assert type(answer) is ModelResponse
        assert answer.choices[0].message.content == "first"
        assert type(failure).__name__ == "BadRequestError"
