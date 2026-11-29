import asyncio
import base64
import logging
from collections.abc import Callable, Coroutine
from typing import Final, Literal, NotRequired, Protocol, TypeAlias, TypedDict, cast

from litellm.caching.dual_cache import DualCache
from litellm.llms.litellm_proxy.skills.handler import LiteLLMSkillsHandler
from litellm.models.skills import LiteLLM_SkillsTable
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.hooks.litellm_skills import SkillsInjectionHook
from litellm.types.utils import CallTypesLiteral

PROXY_LOGGER: Final = "LiteLLM Proxy"

Entry: TypeAlias = None | bool | int | float | str | bytes | list["Entry"] | dict[str, "Entry"]


class SkillSpec(TypedDict):
    status: Literal["found", "missing", "error"]
    row: NotRequired[dict[str, Entry]]
    message: NotRequired[str]


class Input(TypedDict):
    call_type: CallTypesLiteral
    data: dict[str, Entry]
    skills: dict[str, SkillSpec]


CallHook: TypeAlias = Callable[
    [UserAPIKeyAuth, DualCache, dict[str, Entry], CallTypesLiteral],
    Coroutine[None, None, Entry],
]


class HookBuilder(Protocol):
    def __call__(self) -> SkillsInjectionHook: ...


def decoded_file_content(content: Entry) -> Entry:
    match content:
        case str():
            return base64.b64decode(content)
        case None | bool() | int() | float() | bytes() | list() | dict():
            return content


def skill_from_row(row: dict[str, Entry]) -> LiteLLM_SkillsTable:
    fields = dict(row)
    content = fields.get("file_content")
    if content is not None:
        fields["file_content"] = decoded_file_content(content)
    return LiteLLM_SkillsTable.model_validate(fields)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/skills.py#L14


class ScriptedLookup:
    def __init__(self, specs: dict[str, SkillSpec]) -> None:
        self.specs = specs

    async def __call__(self, skill_id: str, **_: UserAPIKeyAuth) -> LiteLLM_SkillsTable | None:
        spec = self.specs.get(skill_id)
        if spec is None or spec["status"] == "missing":
            return None
        if spec["status"] == "error":
            message = spec.get("message")
            if message is None:
                raise ValueError("error skill spec without a message")
            raise RuntimeError(message)
        row = spec.get("row")
        if row is None:
            raise ValueError("found skill spec without a row")
        return skill_from_row(row)


def encoded(value: Entry) -> Entry:
    match value:
        case bytes():
            return base64.b64encode(value).decode("ascii")
        case list():
            return [encoded(item) for item in value]
        case dict():
            return {key: encoded(item) for key, item in value.items()}
        case None | bool() | int() | float() | str():
            return value


def run(input_value: Input) -> Entry:
    logger = logging.getLogger(PROXY_LOGGER)
    was_disabled = logger.disabled
    logger.disabled = True
    build: HookBuilder = SkillsInjectionHook
    hook = build()
    original_lookup = LiteLLMSkillsHandler.fetch_skill_from_db
    type.__setattr__(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/litellm_proxy/skills/handler.py#L199-L212
        LiteLLMSkillsHandler, "fetch_skill_from_db", ScriptedLookup(input_value["skills"])
    )
    try:
        call_hook = cast(CallHook, hook.async_pre_call_hook)  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/hooks/litellm_skills/main.py#L118-L182
        outcome = asyncio.run(
            call_hook(UserAPIKeyAuth(), DualCache(), input_value["data"], input_value["call_type"])
        )
    finally:
        type.__setattr__(LiteLLMSkillsHandler, "fetch_skill_from_db", original_lookup)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/litellm_proxy/skills/handler.py#L199-L212
        logger.disabled = was_disabled
    return encoded(outcome)
