import asyncio
import inspect
from typing import Final

import pytest
from completion_server import OPENAI, CallArgument
from pydantic import JsonValue
from test_completion import MESSAGES, NO_TIMEOUT, OPENAI_API_ERROR, RatelimitedError
from test_router_calls import HI, final_usage, guarded

from betterlite._completion.completion import settle_outcome
from betterlite.exceptions import BadRequestError, RateLimitError, Timeout
from betterlite.main import completion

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
        ("openai/gpt-4.1-mini", OPENAI.APIError("refused", None, body=None), OPENAI_API_ERROR),
    ],
)
def test_async_raised_mock_prices(
    model: str, mock: str | BaseException | None, raised: type[BaseException]
) -> None:
    # the awaitable registers before Python raises its mock, but a mock timeout raises first
    # and an openai package error skips it, a listed deviation
    pending = completion(
        model, MESSAGES, timeout=NO_TIMEOUT, mock_timeout=mock is None, mock_response=mock,
        acompletion=True, input_cost_per_token=0.1, output_cost_per_token=0.2,
    )
    assert inspect.isawaitable(pending)
    with pytest.raises(raised):
        asyncio.run(settle_outcome(pending))
    expected = billed("litellm", model) if raised in (Timeout, OPENAI_API_ERROR) else [1.0, 1.0]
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
    # betterlite keys a prefixed name as openai/openai/..., a listed deviation, and bills gpt-4o
    plain = [1.0, 1.0] if base == "priced-base" else [3e-5, 3e-5]
    assert costs == pytest.approx([1.0, 1.0, *plain])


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
