from typing import Final, TypedDict

from litellm.proxy.guardrails.guardrail_hooks.litellm_content_filter.content_filter import (
    ContentFilterGuardrail,
)
from litellm.types.guardrails import BlockedWord
from pydantic import JsonValue as Json
from pydantic import TypeAdapter


class Input(TypedDict):
    blocked_words: list[BlockedWord]
    text: str


class Match(TypedDict):
    keyword: str
    action: str
    description: str | None


INPUT: Final[TypeAdapter[Input]] = TypeAdapter(Input)


def run(input_value: dict[str, Json]) -> Match | None:
    request = INPUT.validate_python(input_value)
    guardrail = ContentFilterGuardrail(
        guardrail_name="blocked-word-lookup",
        blocked_words=request["blocked_words"],
    )
    found = guardrail._check_blocked_words(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/guardrails/guardrail_hooks/litellm_content_filter/content_filter.py#L1173-L1207
        request["text"]
    )
    if found is None:
        return None
    keyword, action, description = found
    return {"keyword": keyword, "action": action.value, "description": description}
