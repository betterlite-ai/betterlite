import asyncio
import time
from collections.abc import Awaitable, Callable
from functools import partial
from typing import Final, Protocol

from betterlite._endpoints.payload import CallValue
from betterlite._responses.calls import aresponses, responses
from betterlite._responses.results import ResponsesAnswer

DEFAULT_RETRIES: Final = 3
BACKOFF_LIMIT: Final = 10.0
# the waits between attempts; a test hands in a recorder of its own
SLEEP: Callable[[float], None] = time.sleep
ASLEEP: Callable[[float], Awaitable[None]] = asyncio.sleep


class RetryCall(Protocol):
    def __call__(
        self, *args: CallValue, **kwargs: CallValue
    ) -> ResponsesAnswer | Awaitable[ResponsesAnswer]: ...


class AsyncRetryCall(Protocol):
    def __call__(
        self, *args: CallValue, **kwargs: CallValue
    ) -> Awaitable[ResponsesAnswer]: ...


# tenacity's stop_after_attempt(n) stops after n attempts and still makes the first one
def attempts_for(num_retries: int | None) -> int:
    if num_retries is None:
        return DEFAULT_RETRIES
    return max(num_retries, 1)


# tenacity's wait_exponential(multiplier=1, max=10), read after the attempt that failed
def backoff_seconds(attempt: int) -> float:
    seconds = 2.0 ** (attempt - 1)
    return min(seconds, BACKOFF_LIMIT)


def retry_kwargs(kwargs: dict[str, CallValue], retry_strategy: str | None) -> bool:
    # the inner call must not retry again, and only exponential_backoff_retry waits between attempts
    kwargs["num_retries"] = 0
    kwargs["max_retries"] = 0
    return retry_strategy == "exponential_backoff_retry"


def responses_with_retries(
    *args: CallValue,
    original_function: RetryCall | None = None,
    num_retries: int | None = None,
    retry_strategy: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAnswer | Awaitable[ResponsesAnswer]:
    function: RetryCall = original_function if original_function is not None else partial(responses)
    attempts = attempts_for(num_retries)
    exponential = retry_kwargs(kwargs, retry_strategy)
    for attempt in range(1, attempts):
        try:
            return function(*args, **kwargs)
        except Exception:  # noqa: BLE001, PERF203  # tenacity retries every exception the call raises  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L6139-L6192
            if exponential:
                SLEEP(backoff_seconds(attempt))
    return function(*args, **kwargs)


async def aresponses_with_retries(
    *args: CallValue,
    original_function: AsyncRetryCall | None = None,
    num_retries: int | None = None,
    retry_strategy: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAnswer:
    function: AsyncRetryCall = (
        original_function if original_function is not None else partial(aresponses)
    )
    attempts = attempts_for(num_retries)
    exponential = retry_kwargs(kwargs, retry_strategy)
    remaining = attempts - 1
    while remaining > 0:
        try:
            return await function(*args, **kwargs)
        except Exception:  # noqa: BLE001, PERF203  # tenacity retries every exception the call raises  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L6139-L6192
            if exponential:
                await ASLEEP(backoff_seconds(attempts - remaining))
            remaining -= 1
    return await function(*args, **kwargs)
