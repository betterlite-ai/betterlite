import asyncio
import io
from contextlib import redirect_stdout
from typing import TypedDict, cast

import litellm
from litellm.proxy.hooks.mcp_semantic_filter import SemanticToolFilterHook
from litellm.proxy.proxy_server import ProxyStartupEvent
from litellm.router import Router
from pydantic import JsonValue


class Input(TypedDict):
    litellm_settings: dict[str, JsonValue]
    router: bool


class Answer(TypedDict):
    registered: int
    embedding_model: str | None
    top_k: int | None
    similarity_threshold: float | None


def run(input_value: Input) -> Answer:
    deployments: list[dict[str, JsonValue]] = [
        {
            "model_name": "embed",
            "litellm_params": {
                "model": "openai/text-embedding-3-small",
                "api_key": "oracle-key",
            },
        },
    ]
    router = Router(model_list=deployments) if input_value["router"] else None
    settings = input_value["litellm_settings"]
    # dispatch.py runs one call per process, so litellm.callbacks starts without a semantic filter hook
    with redirect_stdout(io.StringIO()):
        asyncio.run(ProxyStartupEvent._initialize_semantic_tool_filter(router, settings))  # type: ignore[misc]  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L10323-L10355
    manager = litellm.logging_callback_manager
    found = manager.get_custom_loggers_for_type(SemanticToolFilterHook)
    hooks = cast("list[SemanticToolFilterHook]", found)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/logging_callback_manager.py#L389-L398
    if not hooks:
        return {
            "registered": 0,
            "embedding_model": None,
            "top_k": None,
            "similarity_threshold": None,
        }
    semantic_filter = hooks[0].filter
    return {
        "registered": len(hooks),
        "embedding_model": semantic_filter.embedding_model,
        "top_k": semantic_filter.top_k,
        "similarity_threshold": semantic_filter.similarity_threshold,
    }
