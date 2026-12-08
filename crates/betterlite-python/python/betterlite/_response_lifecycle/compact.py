from collections.abc import Awaitable

from betterlite._endpoints.payload import CallValue
from betterlite._response_lifecycle.payload import (
    awaited,
    compact_answered,
    compact_values,
    request_headers,
    settled,
)
from betterlite.types.responses.api_response import ResponsesAPIResponse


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
    return settled("compact", values, compact_answered, asynchronous=asynchronous)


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
