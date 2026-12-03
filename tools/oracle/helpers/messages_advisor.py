import asyncio
import sys
from types import ModuleType
from typing import Final, TypedDict, cast

import litellm
from litellm.llms.anthropic.pass_through.messages.interceptors.advisor import (
    AdvisorOrchestrationHandler,
)
from pydantic import JsonValue

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
MESSAGES_MODULE: Final = "litellm.messages"
NAMED: Final[frozenset[str]] = frozenset(
    {
        "model",
        "messages",
        "tools",
        "stream",
        "max_tokens",
        "custom_llm_provider",
        "api_key",
        "api_base",
        "metadata",
    }
)


class Settings(TypedDict):
    allow_client_side_credentials: bool
    user_url_validation: bool
    tls_verification_disabled: bool


class Call(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]]
    tools: list[dict[str, JsonValue]] | None
    stream: bool
    max_tokens: int
    custom_llm_provider: str | None
    api_key: str | None
    api_base: str | None
    metadata: dict[str, JsonValue] | None
    kwargs: dict[str, JsonValue]


class Input(TypedDict):
    settings: Settings
    call: Call
    executor: list[dict[str, JsonValue]]
    advisor: list[dict[str, JsonValue]]


class ProxyServer(ModuleType):
    general_settings: dict[str, JsonValue]


class Messages(ModuleType):
    executor: list[dict[str, JsonValue]]
    advisor: list[dict[str, JsonValue]]
    calls: list[JsonValue]

    async def anthropic_messages(self, **kwargs: JsonValue) -> dict[str, JsonValue]:
        view: dict[str, JsonValue] = {}
        extras: dict[str, JsonValue] = {}
        for key, value in kwargs.items():
            if key in NAMED:
                view[key] = value
            else:
                extras[key] = value
        for key in NAMED:
            if key not in view:
                view[key] = None
        view["kwargs"] = extras
        tools = view["tools"]
        role = "advisor" if tools is None else "executor"
        view["role"] = role
        queue = self.executor if role == "executor" else self.advisor
        answer = queue.pop(0)
        self.calls.append(view)
        return answer


def run(input_value: Input) -> JsonValue:
    settings = input_value["settings"]
    call = input_value["call"]
    proxy_server = ProxyServer(PROXY_MODULE)
    proxy_server.general_settings = {
        "allow_client_side_credentials": settings["allow_client_side_credentials"],
    }
    sys.modules[PROXY_MODULE] = proxy_server
    messages = Messages(MESSAGES_MODULE)
    messages.executor = list(input_value["executor"])
    messages.advisor = list(input_value["advisor"])
    messages.calls = []
    sys.modules[MESSAGES_MODULE] = messages
    litellm.ssl_verify = not settings["tls_verification_disabled"]
    litellm.user_url_validation = settings["user_url_validation"]
    extra: dict[str, JsonValue] = dict(call["kwargs"])
    metadata = call["metadata"]
    if metadata is not None:
        extra["metadata"] = metadata
    handler = AdvisorOrchestrationHandler()
    response = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/interceptors/advisor.py#L69
        dict[str, JsonValue],
        asyncio.run(
            handler.handle(  # type: ignore[misc]  # pyright: ignore[reportUnknownMemberType, reportUnknownArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/interceptors/advisor.py#L69
                model=call["model"],
                messages=call["messages"],
                tools=call["tools"],
                stream=call["stream"],
                max_tokens=call["max_tokens"],
                custom_llm_provider=call["custom_llm_provider"],
                **extra,
            )
        ),
    )
    result: dict[str, JsonValue] = {"outcome": response, "calls": messages.calls}
    return result
