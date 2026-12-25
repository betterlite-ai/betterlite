import asyncio
import time
from collections.abc import Awaitable, Callable
from functools import partial
from typing import Final, Protocol, runtime_checkable

from betterlite._endpoints.payload import CallValue
from betterlite._responses.calls import aresponses, responses
from betterlite._responses.results import ResponsesAnswer

DEFAULT_RETRIES: Final = 3
BACKOFF_LIMIT: Final = 10.0
# the waits between attempts; a test hands in a recorder of its own
sleep: Callable[[float], None] = time.sleep
asleep: Callable[[float], Awaitable[None]] = asyncio.sleep


@runtime_checkable
class RetryCall(Protocol):
    def __call__(
        self, *args: CallValue, **kwargs: CallValue
    ) -> ResponsesAnswer | Awaitable[ResponsesAnswer]: ...


@runtime_checkable
class AsyncRetryCall(Protocol):
    def __call__(
        self, *args: CallValue, **kwargs: CallValue
    ) -> Awaitable[ResponsesAnswer]: ...


# tenacity's stop_after_attempt(n) stops after n attempts and still makes the first one
def attempts_for(num_retries: CallValue) -> int:
    if num_retries is None:
        return DEFAULT_RETRIES
    match num_retries:
        case int() as count:
            return max(count, 1)
        case object():
            raise TypeError("num_retries must be an integer")


# tenacity's wait_exponential(multiplier=1, max=10), read after the attempt that failed
def backoff_seconds(attempt: int) -> float:
    seconds = 2.0 ** (attempt - 1)
    return min(seconds, BACKOFF_LIMIT)


def retry_options(kwargs: dict[str, CallValue]) -> tuple[int, bool]:
    attempts = attempts_for(kwargs.pop("num_retries", None))
    strategy = kwargs.pop("retry_strategy", None)
    # the inner call must not retry again, and only exponential_backoff_retry waits between attempts
    kwargs["num_retries"] = 0
    kwargs["max_retries"] = 0
    match strategy:
        case str() | None:
            return attempts, strategy == "exponential_backoff_retry"
        case object():
            raise TypeError("retry_strategy must be a string")


def responses_with_retries(
    *args: CallValue,
    **kwargs: CallValue,
) -> ResponsesAnswer | Awaitable[ResponsesAnswer]:
    attempts, exponential = retry_options(kwargs)
    function: RetryCall = partial(responses)
    original = kwargs.pop("original_function", None)
    if original is not None:
        match original:
            case RetryCall() as callback:
                function = callback
            case object():
                raise TypeError("original_function must be callable")
    for attempt in range(1, attempts):
        try:
            return function(*args, **kwargs)
        except Exception:  # noqa: BLE001, PERF203  # tenacity retries every exception the call raises  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L6139-L6192
            if exponential:
                sleep(backoff_seconds(attempt))
    return function(*args, **kwargs)


async def aresponses_with_retries(
    *args: CallValue,
    **kwargs: CallValue,
) -> ResponsesAnswer:
    attempts, exponential = retry_options(kwargs)
    function: AsyncRetryCall = partial(aresponses)
    original = kwargs.pop("original_function", None)
    if original is not None:
        match original:
            case AsyncRetryCall() as callback:
                function = callback
            case object():
                raise TypeError("original_function must be callable")
    remaining = attempts - 1
    while remaining > 0:
        try:
            return await function(*args, **kwargs)
        except Exception:  # noqa: BLE001, PERF203  # tenacity retries every exception the call raises  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L6139-L6192
            if exponential:
                await asleep(backoff_seconds(attempts - remaining))
            remaining -= 1
    return await function(*args, **kwargs)
