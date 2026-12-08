from collections.abc import Awaitable

from betterlite._endpoints.payload import CallValue
from betterlite._response_lifecycle.payload import (
    answered,
    awaited,
    read_values,
    request_headers,
    settled,
)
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
    return settled("get", values, answered, asynchronous=asynchronous)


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
