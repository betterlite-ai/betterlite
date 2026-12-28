import asyncio
from contextlib import closing
from typing import Final, Literal

import httpx
import pytest
from completion_server import GOOD_KEY, GOOD_MODEL, model_response
from pydantic import JsonValue, TypeAdapter
from test_native_router_call import deployment, generic_error_payload
from test_router_calls import PROMPT
from test_text_completion import TextServer

from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._completion.completion import settle_outcome
from betterlite.exceptions import Timeout

DEADLINE: Final = 23.5
ADDRESS: Final[TypeAdapter[tuple[str, int]]] = TypeAdapter(tuple[str, int])


def check_chat_timeout(entry: dict[str, JsonValue], *, asynchronous: bool) -> None:
    timeout = httpx.Timeout(8, connect=1)
    router = Router([entry], num_retries=0, default_litellm_params={
        "model": "chat", "timeout": timeout, "acompletion": asynchronous,
    })
    copied = router.default_litellm_params["timeout"]
    assert copied is not timeout
    assert router.chat.params["timeout"] == timeout
    assert router.chat.params["timeout"] is copied
    outcome = router.chat.completions.create(messages=PROMPT)
    assert model_response(asyncio.run(settle_outcome(outcome))).model == GOOD_MODEL


def check_chat_bias(*, asynchronous: bool) -> tuple[JsonValue, JsonValue]:
    with closing(TextServer()) as server:
        entry = deployment("chat", f"openai/{GOOD_MODEL}", server.url, GOOD_KEY)
        defaults: dict[str, CallValue] = {
            "acompletion": asynchronous, "logit_bias": {12: -3}, "model": "other",
            "metadata": {"labels": {1: "first"}},
        }
        router = Router([entry], num_retries=0, default_litellm_params=defaults)
        outcome = router.chat.completions.create(messages=PROMPT, model="chat")
        asyncio.run(settle_outcome(outcome))
        (sent,) = server.calls
    assert router.chat.params["logit_bias"] == defaults["logit_bias"] == {12: -3}
    assert router.chat.params["metadata"] == {"labels": {1: "first"}, "caching_groups": None}
    return sent["body"]["model"], sent["body"]["logit_bias"]


class ProbeRouter(Router):
    async def generic_stream(self) -> None:
        body = (
            '{"call_type":"text_completion","args":{"model":"group","prompt":"hi",'
            '"stream":true,"timeout":7}}'
        )
        failure = await generic_error_payload(self._native_router, body)
        assert failure["type"] == "Timeout"


class PendingRequest:
    def __init__(self) -> None:
        self.arrivals: list[float] = []

    async def accept(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            await reader.readuntil(b"\r\n\r\n")
            self.arrivals.append(asyncio.get_running_loop().time())
            await asyncio.wait_for(reader.read(), timeout=30)
        finally:
            writer.close()
            await writer.wait_closed()

    async def measure(
        self, method: Literal["sync", "async", "generic"], constructor: float | None,
        deployed: float | None = None, requested: float | None = None,
    ) -> float:
        async with await asyncio.start_server(self.accept, "127.0.0.1", 0) as server:
            host, port = ADDRESS.validate_python(next(iter(server.sockets)).getsockname())
            name = "gpt-3.5-turbo-instruct" if method == "generic" else GOOD_MODEL
            entry = deployment("group", f"openai/{name}", f"http://{host}:{port}/v1", GOOD_KEY)
            if deployed is not None:
                params = JSON_OBJECT.validate_python(entry["litellm_params"])
                entry["litellm_params"] = {**params, "stream_timeout": deployed}
            router = ProbeRouter(
                [entry], num_retries=0, timeout=constructor,
                default_litellm_params=None if method == "generic" else {"stream_timeout": 4},
            )
            if method == "generic":
                await router.generic_stream()
            else:
                pending = asyncio.to_thread(
                    router.completion, "group", PROMPT, stream=True, timeout=7,
                    stream_timeout=requested,
                ) if method == "sync" else router.acompletion(
                    "group", PROMPT, stream=True, timeout=7, stream_timeout=requested,
                )
                with pytest.raises(Timeout):
                    await pending
            (received,) = self.arrivals
            return asyncio.get_running_loop().time() - received


async def stream_deadlines(kind: Literal["chat", "generic"]) -> tuple[float, ...]:
    async with asyncio.timeout(35):
        if kind == "chat":
            sync, asynchronous, deployment_limit, request_limit = await asyncio.gather(
                PendingRequest().measure("sync", 5), PendingRequest().measure("async", 5),
                PendingRequest().measure("sync", 5, deployed=10),
                PendingRequest().measure("async", 5, deployed=10, requested=2),
            )
            return sync, asynchronous, deployment_limit, request_limit
        left, right = await asyncio.gather(
            PendingRequest().measure("generic", None), PendingRequest().measure("generic", 5),
        )
        return left, right
