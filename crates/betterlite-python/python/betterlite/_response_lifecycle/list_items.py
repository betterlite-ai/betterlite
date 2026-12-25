from collections.abc import Awaitable
from typing import Literal

from pydantic import JsonValue

from betterlite._endpoints.payload import CallValue
from betterlite._response_lifecycle.payload import (
    awaited,
    read_page,
    read_values,
    request_headers,
    settled,
)


def list_input_items(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1850-L1925
    response_id: str,
    after: str | None = None,
    before: str | None = None,
    include: list[str] | None = None,
    limit: int = 20,
    order: Literal["asc", "desc"] = "desc",
    extra_headers: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> dict[str, JsonValue] | Awaitable[dict[str, JsonValue]]:
    asynchronous = kwargs.pop("alist_input_items", None) is True
    values = read_values(
        {
            "response_id": response_id,
            "after": after,
            "before": before,
            "include": include,
            "limit": limit,
            "order": order,
            "extra_headers": request_headers(extra_headers),
            "timeout": timeout,
            "custom_llm_provider": custom_llm_provider,
            "client": kwargs.get("client"),
            "shared_session": kwargs.get("shared_session"),
        },
        kwargs,
    )
    return settled("list", values, read_page, asynchronous=asynchronous)


async def alist_input_items(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1794-L1846
    response_id: str,
    after: str | None = None,
    before: str | None = None,
    include: list[str] | None = None,
    limit: int = 20,
    order: Literal["asc", "desc"] = "desc",
    extra_headers: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> dict[str, JsonValue]:
    kwargs["alist_input_items"] = True
    pending = list_input_items(
        response_id,
        after,
        before,
        include,
        limit,
        order,
        extra_headers,
        timeout,
        custom_llm_provider,
        **kwargs,
    )
    return await awaited(pending)
