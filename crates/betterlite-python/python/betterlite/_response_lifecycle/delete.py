from collections.abc import Awaitable

from betterlite._endpoints.payload import CallValue
from betterlite._response_lifecycle.payload import (
    awaited,
    read_deleted,
    request_headers,
    settled,
    write_values,
)
from betterlite.types.responses import DeleteResponseResult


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
    return settled("delete", values, read_deleted, asynchronous=asynchronous)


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
