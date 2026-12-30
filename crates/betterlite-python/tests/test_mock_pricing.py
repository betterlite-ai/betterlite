import asyncio
import importlib
import inspect
import json
from collections.abc import AsyncIterator, Iterator
from contextlib import contextmanager
from typing import Final, Protocol, TypedDict, runtime_checkable

import pytest
from completion_server import OPENAI, CallArgument, LiteLLMSync
from pydantic import InstanceOf, JsonValue, TypeAdapter
from test_completion import (
    MESSAGES,
    NO_TIMEOUT,
    OPENAI_API_ERROR,
    RatelimitedError,
    SerializedChunk,
)

from betterlite._completion.arguments import JSON, CallValue
from betterlite._completion.completion import settle_outcome
from betterlite.exceptions import BadRequestError, RateLimitError, Timeout
from betterlite.main import completion

HI: Final[dict[str, JsonValue]] = {"choices": [{"delta": {"content": "hi"}}]}


class ReferenceRouter(Protocol):
    def completion(self, **kwargs: CallValue) -> Iterator[SerializedChunk]: ...
    async def acompletion(self, **kwargs: CallValue) -> AsyncIterator[SerializedChunk]: ...

class RouterFactory(Protocol):
    def __call__(
        self, *, model_list: list[dict[str, JsonValue]],
        default_litellm_params: dict[str, CallValue], num_retries: int,
    ) -> ReferenceRouter: ...

class Reference(Protocol):
    def __getattr__(self, name: str) -> RouterFactory: ...


class Billed(TypedDict):
    prompt_tokens: int
    completion_tokens: int
    cost: float

class Closing(TypedDict):
    usage: Billed

class Modules(Protocol):
    def __getattr__(self, name: str) -> ReferenceRouter: ...

CLOSING: Final = TypeAdapter(Closing)

async def streamed(
    library: str, entry: dict[str, JsonValue] | None, data: dict[str, JsonValue],
    options: dict[str, CallArgument], *, sync: bool,
) -> list[SerializedChunk]:
    # one mock through either iterator of the library, direct or on a one-deployment Router
    types: LiteLLMSync = importlib.import_module(f"{library}.types.utils")
    kind = data.get("object")
    build = types.ModelResponse if kind == "chat.completion" else types.ModelResponseStream
    mock = build(**data)
    prompt: list[JsonValue] = [{"role": "user", "content": "Hi"}]
    kwargs: dict[str, CallArgument] = {"messages": prompt, "mock_response": mock, **options}
    kwargs.update(stream=True, stream_options={"include_usage": True})
    calls: ReferenceRouter
    if entry is None:
        modules: Modules = importlib.import_module(library)
        calls = modules.main
    else:
        factory: Reference = importlib.import_module(library)
        calls = factory.Router(model_list=[entry], default_litellm_params={}, num_retries=0)
        kwargs["model"] = entry["model_name"]
    if sync:
        return list(calls.completion(**kwargs))
    return [item async for item in await calls.acompletion(**kwargs)]

async def final_usage(
    library: str, entry: dict[str, JsonValue] | None, data: dict[str, JsonValue],
    options: dict[str, CallArgument],
) -> list[Billed]:
    runs = [await streamed(library, entry, data, options, sync=sync) for sync in (True, False)]
    dumps = [chunks[-1].model_dump_json(exclude_none=True) for chunks in runs]
    return [CLOSING.validate_json(text)["usage"] for text in dumps]


class Check(Protocol):
    def __call__(self, value: CallValue, /, **options: CallValue) -> JsonValue: ...

@runtime_checkable
class Encoder(Protocol):
    dumps: Check

@runtime_checkable
class Validator(Protocol):
    validate_python: Check

def holds(value: CallValue, target: CallValue) -> bool:
    match value:
        case dict():
            return value is target or any(holds(member, target) for member in value.values())
        case list():
            return value is target or any(holds(member, target) for member in value)
        case object():
            return value is target

class Guard:
    # JSON validation or encoding that reaches the collection a limit must stop fails the test
    def __init__(self, target: CallValue, check: Check) -> None:
        self.target, self.check = target, check
    def __call__(self, value: CallValue, /, **options: CallValue) -> JsonValue:
        assert not holds(value, self.target), "JSON handling reached the oversized collection"
        return self.check(value, **options)

@contextmanager
def guarded(target: CallValue) -> Iterator[None]:
    encoders: TypeAdapter[Encoder] = TypeAdapter(InstanceOf[Encoder])
    validators: TypeAdapter[Validator] = TypeAdapter(InstanceOf[Validator])
    encoder, validator = encoders.validate_python(json), validators.validate_python(JSON)
    dumps, validate = encoder.dumps, validator.validate_python
    encoder.dumps, validator.validate_python = Guard(target, dumps), Guard(target, validate)
    try:
        yield
    finally:
        encoder.dumps, validator.validate_python = dumps, validate


# fixed counts, so the registered pair bills 0.1 * 8 + 0.2 * 1
COUNTS: Final[dict[str, JsonValue]] = {"prompt_tokens": 8, "completion_tokens": 1}
COUNTED: Final[dict[str, JsonValue]] = {**HI, "usage": COUNTS}


def billed(library: str, model: str) -> list[float]:
    # a later mock stream without rates, on a fresh session of the same interpreter
    options: dict[str, CallArgument] = {"model": model}
    return [row["cost"] for row in asyncio.run(final_usage(library, None, COUNTED, options))]


@pytest.mark.parametrize(
    ("model", "mock", "raised"),
    [
        ("openai/priced-before-timeout", None, Timeout),
        ("openai/priced-before-text", "litellm.RateLimitError", RateLimitError),
        ("openai/priced-before-error", RatelimitedError("slow down"), RateLimitError),
        (
            "openai/priced-before-api-error",
            BadRequestError("refused", "priced-before-api-error", "openai"),
            BadRequestError,
        ),
    ],
)
def test_raised_mock_keeps_prices(
    model: str, mock: str | Exception | None, raised: type[Exception]
) -> None:
    # Python raises each of these itself, after completion() has registered the call's prices
    with pytest.raises(raised):
        completion(
            model, MESSAGES, timeout=NO_TIMEOUT, mock_timeout=mock is None, mock_response=mock,
            input_cost_per_token=0.1, output_cost_per_token=0.2,
        )
    assert billed("betterlite", model) == pytest.approx((1.0, 1.0))


@pytest.mark.parametrize(
    ("model", "mock", "raised"),
    [
        ("openai/gpt-4.1-nano", None, Timeout),
        ("openai/priced-async-text", "litellm.RateLimitError", RateLimitError),
        ("openai/priced-async-error", RatelimitedError("slow down"), RateLimitError),
        ("openai/priced-foreign", OPENAI.APIError("refused", None, body=None), OPENAI_API_ERROR),
    ],
)
def test_async_raised_mock_prices(
    model: str, mock: str | BaseException | None, raised: type[BaseException]
) -> None:
    # the awaitable registers before Python raises its mock, but a mock timeout raises first
    pending = completion(
        model, MESSAGES, timeout=NO_TIMEOUT, mock_timeout=mock is None, mock_response=mock,
        acompletion=True, input_cost_per_token=0.1, output_cost_per_token=0.2,
    )
    assert inspect.isawaitable(pending)
    with pytest.raises(raised):
        asyncio.run(settle_outcome(pending))
    expected = billed("litellm", model) if raised is Timeout else [1.0, 1.0]
    assert billed("betterlite", model) == pytest.approx(expected)


@pytest.mark.parametrize("base", ["priced-base", "openai/priced-base"])
def test_base_model_registration(base: str) -> None:
    # the cost calculator prefixes base_model with its provider and bills the earlier registration
    rates: dict[str, CallArgument] = {"input_cost_per_token": 0.1, "output_cost_per_token": 0.2}
    costs: list[float] = []
    for library in ("litellm", "betterlite"):
        asyncio.run(final_usage(library, None, COUNTED, {"model": "openai/priced-base", **rates}))
        options: dict[str, CallArgument] = {"model": "openai/gpt-4o", "base_model": base}
        rows = asyncio.run(final_usage(library, None, COUNTED, options))
        costs += [row["cost"] for row in rows]
    assert costs == pytest.approx((1.0, 1.0, 1.0, 1.0))


def test_search_sizes_merge() -> None:
    # register_model merges search sizes one key at a time, so the second call keeps medium 0.4
    model = "openai/gpt-4o-mini-search-preview"
    notes: list[JsonValue] = [{"type": "url_citation"}]
    cited: list[JsonValue] = [{"delta": {"content": "hi", "annotations": notes}}]
    data: dict[str, JsonValue] = {"choices": cited, "usage": COUNTS}
    costs: list[float] = []
    for size, rate in (("search_context_size_medium", 0.4), ("search_context_size_low", 0.1)):
        options: dict[str, CallArgument] = {"model": model, "input_cost_per_token": 0.1}
        options.update(output_cost_per_token=0.2, search_context_cost_per_query={size: rate})
        rows = asyncio.run(final_usage("betterlite", None, data, options))
        costs += [row["cost"] for row in rows]
    assert costs == pytest.approx((1.4, 1.4, 1.4, 1.4))


@pytest.mark.parametrize("nested", [False, True])
def test_timeout_tier_limits(*, nested: bool) -> None:
    # a streamed timeout is a mock dispatch too, so its tier tables are checked before JSON handling
    tiers: list[JsonValue] = [{}] * 129
    info: dict[str, JsonValue] | None = {"tiered_pricing": tiers} if nested else None
    with guarded(tiers), pytest.raises(ValueError, match=r"^too many pricing tiers$"):
        completion(
            "openai/priced-timeout-tiers", MESSAGES, stream=True, timeout=NO_TIMEOUT,
            mock_timeout=True, tiered_pricing=None if nested else tiers, model_info=info,
            input_cost_per_token=0.1, output_cost_per_token=0.2,
        )
