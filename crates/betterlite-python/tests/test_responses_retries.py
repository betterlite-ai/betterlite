import asyncio
import importlib
from collections.abc import Awaitable
from typing import Final, Protocol, TypeAlias, runtime_checkable

import pytest
from pydantic import JsonValue
from responses_server import BAD_KEY, ResponsesServer

from betterlite._completion.arguments import SessionLike
from betterlite._endpoints.payload import CallValue
from betterlite._responses import retries
from betterlite._responses.results import ResponsesAnswer
from betterlite._responses.retries import backoff_seconds
from betterlite.exceptions import AuthenticationError
from betterlite.responses.main import (
    aresponses_with_retries,
    mock_responses_api_response,
    responses_with_retries,
)

INPUT: Final = "hi"
MODEL: Final = "gpt-4o"
FAILURES: Final = 2
ATTEMPTS: Final = 3
NO_RETRIES: Final = 0
WAIT_FIRST: Final = 1.0
WAIT_SECOND: Final = 2.0
WAIT_FOURTH: Final = 8.0
WAIT_LIMIT: Final = 10.0
ONE_CALL: Final = 1
ERROR_TEXT: Final = "provider failed"
CallArgument: TypeAlias = JsonValue | SessionLike


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self) -> dict[str, JsonValue]: ...


class SyncCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> JsonValue: ...


class AsyncCall(Protocol):
    def __call__(
        self, *args: CallArgument, **kwargs: CallArgument
    ) -> Awaitable[JsonValue]: ...


class LiteLLM(Protocol):
    def __getattr__(self, name: str) -> SyncCall: ...


class LiteLLMAsync(Protocol):
    def __getattr__(self, name: str) -> AsyncCall: ...


class ErrorClasses(Protocol):
    def __getattr__(self, name: str) -> type[Exception]: ...


LITELLM: LiteLLM = importlib.import_module("litellm")
LITELLM_ASYNC: LiteLLMAsync = importlib.import_module("litellm")
LITELLM_ERRORS: ErrorClasses = importlib.import_module("litellm")


class FailingCall:
    def __init__(self, failures: int, error: Exception) -> None:
        self.failures = failures
        self.error = error
        self.calls = 0
        self.kwargs: list[dict[str, CallValue]] = []

    def __call__(self, *_args: CallValue, **kwargs: CallValue) -> ResponsesAnswer:
        self.calls += 1
        self.kwargs.append(dict(kwargs))
        if self.calls <= self.failures:
            raise self.error
        return mock_responses_api_response()


class AsyncFailingCall:
    def __init__(self, failures: int, error: Exception) -> None:
        self.failures = failures
        self.error = error
        self.calls = 0
        self.kwargs: list[dict[str, CallValue]] = []

    async def __call__(self, *_args: CallValue, **kwargs: CallValue) -> ResponsesAnswer:
        await asyncio.sleep(0)
        self.calls += 1
        self.kwargs.append(dict(kwargs))
        if self.calls <= self.failures:
            raise self.error
        return mock_responses_api_response()


class RecordingSleep:
    def __init__(self) -> None:
        self.waits: list[float] = []

    def __call__(self, seconds: float) -> None:
        self.waits.append(seconds)


class AsyncRecordingSleep:
    def __init__(self) -> None:
        self.waits: list[float] = []

    async def __call__(self, seconds: float) -> None:
        self.waits.append(seconds)


def dump_of(
    answer: ResponsesAnswer | Awaitable[ResponsesAnswer] | JsonValue,
) -> dict[str, JsonValue]:
    match answer:
        case Dumpable():
            return answer.model_dump()
        case object():
            raise AssertionError("the retry wrapper did not answer with a response")


def test_retries_match_litellm() -> None:
    error = RuntimeError(ERROR_TEXT)
    ours_fake = FailingCall(FAILURES, error)
    reference_fake = FailingCall(FAILURES, error)
    ours = responses_with_retries(
        original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    reference: JsonValue = LITELLM.responses_with_retries(
        original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    assert ours_fake.calls == reference_fake.calls
    assert dump_of(ours) == dump_of(reference)
    assert ours_fake.kwargs == reference_fake.kwargs
    assert ours_fake.kwargs[0]["num_retries"] == NO_RETRIES
    assert ours_fake.kwargs[0]["max_retries"] == NO_RETRIES


def test_zero_retries_calls_once() -> None:
    error = RuntimeError(ERROR_TEXT)
    ours_fake = FailingCall(FAILURES, error)
    reference_fake = FailingCall(FAILURES, error)
    with pytest.raises(RuntimeError):
        responses_with_retries(
            original_function=ours_fake, num_retries=NO_RETRIES, model=MODEL, input=INPUT,
        )
    with pytest.raises(RuntimeError):
        LITELLM.responses_with_retries(
            original_function=reference_fake, num_retries=NO_RETRIES, model=MODEL, input=INPUT,
        )
    assert ours_fake.calls == reference_fake.calls
    assert ours_fake.calls == ONE_CALL


def test_defaults_reach_the_server() -> None:
    with ResponsesServer() as server:
        with pytest.raises(AuthenticationError) as ours_caught:
            responses_with_retries(
                input=INPUT, model=MODEL, api_base=server.url, api_key=BAD_KEY,
            )
        ours_calls = len(server.calls)
        del server.calls[:]
        with pytest.raises(LITELLM_ERRORS.AuthenticationError) as reference_caught:
            LITELLM.responses_with_retries(
                input=INPUT, model=MODEL, api_base=server.url, api_key=BAD_KEY,
            )
        reference_calls = len(server.calls)
    assert ours_calls == reference_calls == ATTEMPTS
    assert type(ours_caught.value).__name__ == type(reference_caught.value).__name__


async def async_defaults_reach() -> tuple[int, int, str, str]:
    with ResponsesServer() as server:
        with pytest.raises(AuthenticationError) as ours_caught:
            await aresponses_with_retries(
                input=INPUT, model=MODEL, api_base=server.url, api_key=BAD_KEY,
            )
        ours_calls = len(server.calls)
        del server.calls[:]
        with pytest.raises(LITELLM_ERRORS.AuthenticationError) as reference_caught:
            await LITELLM_ASYNC.aresponses_with_retries(
                input=INPUT, model=MODEL, api_base=server.url, api_key=BAD_KEY,
            )
        reference_calls = len(server.calls)
    return (
        ours_calls,
        reference_calls,
        type(ours_caught.value).__name__,
        type(reference_caught.value).__name__,
    )


def test_async_defaults_reach() -> None:
    ours_calls, reference_calls, ours_class, reference_class = asyncio.run(
        async_defaults_reach()
    )
    assert ours_calls == reference_calls == ATTEMPTS
    assert ours_class == reference_class


def test_retries_raise_last_error() -> None:
    ours_error = RuntimeError(ERROR_TEXT)
    reference_error = RuntimeError(ERROR_TEXT)
    ours_fake = FailingCall(ATTEMPTS * FAILURES, ours_error)
    reference_fake = FailingCall(ATTEMPTS * FAILURES, reference_error)
    with pytest.raises(RuntimeError) as ours_caught:
        responses_with_retries(
            original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
        )
    with pytest.raises(RuntimeError) as reference_caught:
        LITELLM.responses_with_retries(
            original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
        )
    assert ours_caught.value is ours_error
    assert reference_caught.value is reference_error
    assert ours_fake.calls == reference_fake.calls == ATTEMPTS


async def async_retry_counts(ours_fake: AsyncFailingCall, reference_fake: AsyncFailingCall) -> int:
    ours = await aresponses_with_retries(
        original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    reference: JsonValue = await LITELLM_ASYNC.aresponses_with_retries(
        original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    assert dump_of(ours) == dump_of(reference)
    return ours_fake.calls


def test_async_retry_matches_ref() -> None:
    error = RuntimeError(ERROR_TEXT)
    ours_fake = AsyncFailingCall(FAILURES, error)
    reference_fake = AsyncFailingCall(FAILURES, error)
    ours_calls = asyncio.run(async_retry_counts(ours_fake, reference_fake))
    assert ours_calls == reference_fake.calls
    assert ours_calls == FAILURES + 1
    assert ours_fake.kwargs == reference_fake.kwargs
    assert ours_fake.kwargs[0]["num_retries"] == NO_RETRIES
    assert ours_fake.kwargs[0]["max_retries"] == NO_RETRIES


async def async_last_errors(
    ours_fake: AsyncFailingCall, reference_fake: AsyncFailingCall
) -> tuple[BaseException, BaseException]:
    with pytest.raises(RuntimeError) as ours_caught:
        await aresponses_with_retries(
            original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
        )
    with pytest.raises(RuntimeError) as reference_caught:
        await LITELLM_ASYNC.aresponses_with_retries(
            original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
        )
    return ours_caught.value, reference_caught.value


def test_async_retries_reraise() -> None:
    ours_error = RuntimeError(ERROR_TEXT)
    reference_error = RuntimeError(ERROR_TEXT)
    ours_fake = AsyncFailingCall(ATTEMPTS * FAILURES, ours_error)
    reference_fake = AsyncFailingCall(ATTEMPTS * FAILURES, reference_error)
    ours, reference = asyncio.run(async_last_errors(ours_fake, reference_fake))
    assert ours is ours_error
    assert reference is reference_error
    assert ours_fake.calls == reference_fake.calls == ATTEMPTS


def test_backoff_schedule() -> None:
    assert backoff_seconds(1) == WAIT_FIRST
    assert backoff_seconds(2) == WAIT_SECOND
    assert backoff_seconds(4) == WAIT_FOURTH
    assert backoff_seconds(5) == WAIT_LIMIT


async def async_failing_retry(fake: AsyncFailingCall) -> None:
    with pytest.raises(RuntimeError):
        await aresponses_with_retries(
            original_function=fake,
            num_retries=ATTEMPTS,
            retry_strategy="exponential_backoff_retry",
            model=MODEL,
            input=INPUT,
        )


def test_backoff_waits() -> None:
    error = RuntimeError(ERROR_TEXT)
    clock = RecordingSleep()
    previous = retries.sleep
    retries.sleep = clock
    try:
        with pytest.raises(RuntimeError):
            responses_with_retries(
                original_function=FailingCall(ATTEMPTS * FAILURES, error),
                num_retries=ATTEMPTS,
                retry_strategy="exponential_backoff_retry",
                model=MODEL,
                input=INPUT,
            )
    finally:
        retries.sleep = previous
    async_clock = AsyncRecordingSleep()
    previous_asleep = retries.asleep
    retries.asleep = async_clock
    try:
        asyncio.run(async_failing_retry(AsyncFailingCall(ATTEMPTS * FAILURES, error)))
    finally:
        retries.asleep = previous_asleep
    assert clock.waits == [WAIT_FIRST, WAIT_SECOND]
    assert async_clock.waits == [WAIT_FIRST, WAIT_SECOND]
