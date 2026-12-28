from typing import Final, TypedDict

import httpx
import litellm
from litellm.proxy.common_request_processing import ProxyBaseLLMRequestProcessing
from pydantic import JsonValue, TypeAdapter


class Input(TypedDict):
    upstream: list[tuple[str, str]] | None
    custom: list[tuple[str, str]]


MERGED: Final[TypeAdapter[dict[str, str]]] = TypeAdapter(dict[str, str])


def run(input_value: Input) -> dict[str, JsonValue]:
    litellm.suppress_debug_info = True
    upstream = input_value["upstream"]
    response_headers = None if upstream is None else httpx.Headers(upstream)
    merged = MERGED.validate_python(
        ProxyBaseLLMRequestProcessing._merge_passthrough_streaming_headers(  # type: ignore[misc]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_request_processing.py#L1699-L1725
            response_headers, dict(input_value["custom"])
        )
    )
    return {"result": [[name, value] for name, value in merged.items()]}
