from collections.abc import Callable
from typing import Final, TypeAlias

from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.anthropic.pass_through.adapters import handler as adapter_handler
from litellm.llms.anthropic.pass_through.adapters.handler import (
    LiteLLMMessagesToCompletionTransformationHandler as MessagesHandler,
)
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter

Prepare: TypeAlias = Callable[..., tuple[dict[str, JsonValue], dict[str, str]]]
PREPARE: Final[TypeAdapter[Prepare]] = TypeAdapter[Prepare](Prepare)


class Translation(BaseModel):
    model_config = ConfigDict(extra="forbid")

    translated: dict[str, JsonValue] | None
    tool_name_mapping: dict[str, str] = Field(default_factory=dict)


class Arguments(BaseModel):
    model_config = ConfigDict(extra="forbid")

    max_tokens: int
    messages: list[dict[str, JsonValue]]
    model: str
    metadata: dict[str, JsonValue] | None = None
    stop_sequences: list[str] | None = None
    stream: bool | None = False
    system: str | list[dict[str, JsonValue]] | None = None
    temperature: float | None = None
    thinking: dict[str, JsonValue] | None = None
    tool_choice: dict[str, JsonValue] | None = None
    tools: list[dict[str, JsonValue]] | None = None
    top_k: int | None = None
    top_p: float | None = None
    output_format: dict[str, JsonValue] | None = None


class Input(BaseModel):
    model_config = ConfigDict(extra="forbid")

    arguments: Arguments
    extra_kwargs: dict[str, JsonValue] = Field(default_factory=dict)
    logging_object: bool = False
    translation: Translation


CALL: Final[TypeAdapter[Input]] = TypeAdapter(Input)


class LoggingFixture(Logging):
    call_type: str = ""

    def __init__(self) -> None:
        pass


class ScriptedAdapter:
    def __init__(self, translation: Translation) -> None:
        self.translation = translation
        self.request: dict[str, JsonValue] | None = None
        self.provider: str | None = None

    # ast-grep-ignore: no-long-names
    def translate_completion_input_params_with_tool_mapping(
        self, request: dict[str, JsonValue], *, custom_llm_provider: str | None = None
    ) -> tuple[dict[str, JsonValue] | None, dict[str, str]]:
        self.request = dict(request)
        self.provider = custom_llm_provider
        translated = self.translation.translated
        if translated is None:
            return (None, self.translation.tool_name_mapping)
        return (dict(translated), self.translation.tool_name_mapping)


class Builder(MessagesHandler):
    def prepare(self) -> Prepare:
        bound = self._prepare_completion_kwargs
        return PREPARE.validate_python(bound)


def extras_of(call: Input) -> tuple[dict[str, JsonValue | Logging], LoggingFixture | None]:
    extras: dict[str, JsonValue | Logging] = {
        key: value for key, value in call.extra_kwargs.items()
    }
    if not call.logging_object or extras.get("litellm_logging_obj") is None:
        return (extras, None)
    fixture = LoggingFixture()
    extras["litellm_logging_obj"] = fixture
    return (extras, fixture)


def logging_of(fixture: LoggingFixture | None) -> dict[str, JsonValue] | None:
    if fixture is None:
        return None
    return {"call_type": fixture.call_type, "stream_options": fixture.stream_options}


def answer(call: Input) -> JsonValue:
    adapter = ScriptedAdapter(call.translation)
    object.__setattr__(adapter_handler, "ANTHROPIC_ADAPTER", adapter)
    extras, fixture = extras_of(call)
    arguments = call.arguments
    prepared, tool_name_mapping = Builder().prepare()(
        max_tokens=arguments.max_tokens,
        messages=arguments.messages,
        model=arguments.model,
        metadata=arguments.metadata,
        stop_sequences=arguments.stop_sequences,
        stream=arguments.stream,
        system=arguments.system,
        temperature=arguments.temperature,
        thinking=arguments.thinking,
        tool_choice=arguments.tool_choice,
        tools=arguments.tools,
        top_k=arguments.top_k,
        top_p=arguments.top_p,
        output_format=arguments.output_format,
        extra_kwargs=extras,
    )
    prepared.pop("litellm_logging_obj", None)
    payload: dict[str, JsonValue] = {
        "request": adapter.request,
        "translation_provider": adapter.provider,
        "kwargs": prepared,
        "tool_name_mapping": tool_name_mapping,
        "logging": logging_of(fixture),
    }
    return payload


def run(input_value: Input) -> JsonValue:
    call = CALL.validate_python(input_value)
    return answer(call)
