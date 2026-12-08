from collections.abc import Awaitable
from typing import Literal

from pydantic import JsonValue

from betterlite._endpoints.payload import CallValue
from betterlite._response_lifecycle.payload import (
    DELETED,
    PAGE,
    answered,
    awaited,
    compact_values,
    read_values,
    request_headers,
    settled,
    write_values,
)
from betterlite.types.responses import DeleteResponseResult
from betterlite.types.responses.api_response import ResponsesAPIResponse


def get_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1689-L1790
    response_id: str,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAPIResponse | Awaitable[ResponsesAPIResponse]:
    asynchronous = kwargs.pop("aget_responses", None) is True
    values = read_values(
        {
            "response_id": response_id,
            "custom_llm_provider": custom_llm_provider,
            "extra_headers": request_headers(extra_headers),
            "extra_query": extra_query,
            "extra_body": extra_body,
            "timeout": timeout,
            "client": kwargs.get("client"),
            "shared_session": kwargs.get("shared_session"),
        },
        kwargs,
    )
    return settled(asynchronous, "get", values, answered)


async def aget_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1614-L1685
    response_id: str,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAPIResponse:
    kwargs["aget_responses"] = True
    pending = get_responses(
        response_id,
        extra_headers,
        extra_query,
        extra_body,
        timeout,
        custom_llm_provider,
        **kwargs,
    )
    return await awaited(pending)


def delete_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1523-L1610
    response_id: str,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> DeleteResponseResult | Awaitable[DeleteResponseResult]:
    asynchronous = kwargs.pop("adelete_responses", None) is True
    values = write_values(
        {
            "operation": "delete",
            "response_id": response_id,
            "custom_llm_provider": custom_llm_provider,
            "extra_headers": request_headers(extra_headers),
            "extra_query": extra_query,
            "extra_body": extra_body,
            "timeout": timeout,
            "client": kwargs.get("client"),
            "shared_session": kwargs.get("shared_session"),
        },
        kwargs,
    )
    return settled(asynchronous, "delete", values, DELETED.validate_python)


async def adelete_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1462-L1558
    response_id: str,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> DeleteResponseResult:
    kwargs["adelete_responses"] = True
    pending = delete_responses(
        response_id,
        extra_headers,
        extra_query,
        extra_body,
        timeout,
        custom_llm_provider,
        **kwargs,
    )
    return await awaited(pending)


def cancel_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1990-L2077
    response_id: str,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAPIResponse | Awaitable[ResponsesAPIResponse]:
    asynchronous = kwargs.pop("acancel_responses", None) is True
    values = write_values(
        {
            "operation": "cancel",
            "response_id": response_id,
            "custom_llm_provider": custom_llm_provider,
            "extra_headers": request_headers(extra_headers),
            "extra_query": extra_query,
            "extra_body": extra_body,
            "timeout": timeout,
            "client": kwargs.get("client"),
            "shared_session": kwargs.get("shared_session"),
        },
        kwargs,
    )
    return settled(asynchronous, "cancel", values, answered)


async def acancel_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1929-L1986
    response_id: str,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAPIResponse:
    kwargs["acancel_responses"] = True
    pending = cancel_responses(
        response_id,
        extra_headers,
        extra_query,
        extra_body,
        timeout,
        custom_llm_provider,
        **kwargs,
    )
    return await awaited(pending)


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
    return settled(asynchronous, "list", values, PAGE.validate_python)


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


def compact_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L2159-L2279
    input: CallValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L2160
    model: str,
    instructions: str | None = None,
    previous_response_id: str | None = None,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAPIResponse | Awaitable[ResponsesAPIResponse]:
    asynchronous = kwargs.pop("acompact_responses", None) is True
    values = compact_values(
        {
            "input": input,
            "model": model,
            "instructions": instructions,
            "previous_response_id": previous_response_id,
            "custom_llm_provider": custom_llm_provider,
            "extra_headers": request_headers(extra_headers),
            "extra_query": extra_query,
            "extra_body": extra_body,
            "timeout": timeout,
        },
        kwargs,
    )
    return settled(asynchronous, "compact", values, answered)


async def acompact_responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L2081-L2155
    input: CallValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L2082
    model: str,
    instructions: str | None = None,
    previous_response_id: str | None = None,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResponsesAPIResponse:
    kwargs["acompact_responses"] = True
    pending = compact_responses(
        input,
        model,
        instructions,
        previous_response_id,
        extra_headers,
        extra_query,
        extra_body,
        timeout,
        custom_llm_provider,
        **kwargs,
    )
    return await awaited(pending)
