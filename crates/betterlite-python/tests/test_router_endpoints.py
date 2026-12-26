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
from vector_server import SEARCH_PATH, SEARCH_QUERY, STORE_ID, VectorServer, search_payload

from betterlite._completion.arguments import JSON_OBJECT
from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._router.calls import native_errors
from betterlite._router.endpoint_table import BoundCall, endpoint_request
from betterlite._router.endpoints import RouterEndpoints
from betterlite._tool_calls import TOOL_CALLS
from betterlite.batches._create_retrieve import LiteLLMBatch
from betterlite.types.llms.openai import OpenAIModerationResponse
from betterlite.types.utils import EmbeddingResponse, ImageResponse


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
        if method.__func__ in (BoundCall.sync, BoundCall.asynchronous)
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
