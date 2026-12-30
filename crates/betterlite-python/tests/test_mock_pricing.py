import asyncio
from typing import Final

import pytest
from completion_server import CallArgument
from pydantic import JsonValue
from test_completion import MESSAGES, NO_TIMEOUT, RatelimitedError
from test_router_calls import HI, final_usage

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
def test_raised_mock_keeps_its_prices(
    model: str, mock: str | Exception | None, raised: type[Exception]
) -> None:
    # Python raises each of these itself, after completion() has registered the call's prices
    with pytest.raises(raised):
        completion(
            model, MESSAGES, timeout=NO_TIMEOUT, mock_timeout=mock is None, mock_response=mock,
            input_cost_per_token=0.1, output_cost_per_token=0.2,
        )
    assert billed("betterlite", model) == pytest.approx((1.0, 1.0))


def test_async_timeout_mock_registers_nothing() -> None:
    # acompletion raises its mock timeout before completion() registers, so the catalog price stays
    model = "openai/gpt-4.1-nano"
    pending = completion(
        model, MESSAGES, timeout=NO_TIMEOUT, mock_timeout=True, acompletion=True,
        input_cost_per_token=0.1, output_cost_per_token=0.2,
    )
    with pytest.raises(Timeout):
        asyncio.run(settle_outcome(pending))
    assert billed("betterlite", model) == pytest.approx(billed("litellm", model))
