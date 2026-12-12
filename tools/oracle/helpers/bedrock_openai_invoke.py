import asyncio
import os
from collections.abc import Callable, Coroutine
from dataclasses import dataclass
from typing import Literal, Protocol, TypedDict, Unpack, cast

import litellm
from litellm.litellm_core_utils.prompt_templates import image_handling
from litellm.llms.bedrock.chat.chat_completions.transformation import (
    AmazonBedrockRuntimeChatCompletionsConfig,
    with_max_completion_tokens,
)
from litellm.llms.bedrock.chat.invoke_transformations.amazon_openai_transformation import (
    AmazonBedrockOpenAIConfig,
)
from pydantic import JsonValue, TypeAdapter


class Message(TypedDict):
    role: str
    content: JsonValue


class Input(TypedDict):
    action: Literal["url", "alias", "map", "headers", "body", "supported"]
    surface: Literal["invoke", "runtime"]
    model: str
    catalog: list[str]
    base: str | None
    options: dict[str, JsonValue]
    requested: dict[str, JsonValue]
    stream: bool
    mode: Literal["sync", "async"]
    messages: list[Message]
    headers: dict[str, str]
    api_key: str | None
    bearer: str | None
    fields: list[str] | None
    metadata: dict[str, str]
    global_drop: bool
    drop_params: bool
    replace_tokens: bool
    supports_reasoning: bool
    data_urls: dict[str, str]


class BodyArgs(TypedDict):
    model: str
    messages: list[Message]
    optional_params: dict[str, JsonValue]
    litellm_params: dict[str, JsonValue]
    headers: dict[str, str]


class UrlArgs(TypedDict):
    api_base: str | None
    api_key: str | None
    model: str
    optional_params: dict[str, JsonValue]
    litellm_params: dict[str, JsonValue]
    stream: bool


class HeaderArgs(BodyArgs):
    api_key: str | None
    api_base: str | None


class Config(Protocol):
    def get_complete_url(self, **kwargs: Unpack[UrlArgs]) -> str: ...
    def transform_request(self, **kwargs: Unpack[BodyArgs]) -> dict[str, JsonValue]: ...
    def async_transform_request(
        self, **kwargs: Unpack[BodyArgs]
    ) -> Coroutine[None, None, dict[str, JsonValue]]: ...
    def validate_environment(self, **kwargs: Unpack[HeaderArgs]) -> dict[str, str]: ...
    def get_supported_openai_params(self, model: str) -> list[str]: ...
    def map_openai_params(
        self,
        non_default_params: dict[str, JsonValue],
        optional_params: dict[str, JsonValue],
        model: str,
        *,
        drop_params: bool,
        **flags: bool,
    ) -> dict[str, JsonValue]: ...


@dataclass(frozen=True)
class Fetch:
    data: dict[str, str]

    def __call__(self, url: str) -> str:
        return self.data[url]


@dataclass(frozen=True)
class AsyncFetch:
    data: dict[str, str]

    async def __call__(self, url: str) -> str:
        return self.data[url]


@dataclass(frozen=True)
class Supports:
    value: bool

    def __call__(self, model: str, custom_llm_provider: str | None = None) -> bool:
        if custom_llm_provider != "bedrock":
            raise ValueError(model)
        return self.value


def invoke(input_value: Input, config: Config) -> JsonValue:
    metadata: dict[str, JsonValue] = dict(input_value["metadata"])
    params: dict[str, JsonValue] = {
        "custom_llm_provider": "bedrock",
        "api_base": input_value["base"],
        "metadata": metadata,
    }
    body_args: BodyArgs = {
        "model": input_value["model"],
        "messages": input_value["messages"],
        "optional_params": input_value["options"],
        "litellm_params": params,
        "headers": input_value["headers"],
    }
    match input_value["action"]:
        case "url":
            return config.get_complete_url(
                api_base=input_value["base"],
                api_key=input_value["api_key"],
                model=input_value["model"],
                optional_params=input_value["options"],
                litellm_params=params,
                stream=input_value["stream"],
            )
        case "alias":
            return TypeAdapter(dict[str, JsonValue]).validate_python(
                with_max_completion_tokens(input_value["options"])
            )
        case "map":
            return config.map_openai_params(
                input_value["requested"],
                input_value["options"],
                input_value["model"],
                drop_params=input_value["drop_params"],
                replace_max_completion_tokens_with_max_tokens=input_value["replace_tokens"],
            )
        case "headers":
            return TypeAdapter(JsonValue).validate_python(
                config.validate_environment(
                    **body_args, api_key=input_value["api_key"], api_base=input_value["base"]
                )
            )
        case "body":
            if input_value["mode"] == "async" and input_value["surface"] == "runtime":
                result = asyncio.run(config.async_transform_request(**body_args))
            else:
                result = config.transform_request(**body_args)
            return result
        case "supported":
            return TypeAdapter(JsonValue).validate_python(
                config.get_supported_openai_params(input_value["model"])
            )


def run(input_value: Input) -> JsonValue:
    if input_value["bearer"] is None:
        os.environ.pop("AWS_BEARER_TOKEN_BEDROCK", None)
    else:
        os.environ["AWS_BEARER_TOKEN_BEDROCK"] = input_value["bearer"]
    litellm.open_ai_chat_completion_models = set(input_value["catalog"])
    litellm.open_ai_text_completion_models = set[str]()
    litellm.drop_params = input_value["global_drop"]
    litellm.bedrock_request_metadata_fields = input_value["fields"]
    old_supports = cast(Callable[[str, str | None], bool], litellm.supports_reasoning)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/utils.py#L3041-L3046
    old_fetch = image_handling.convert_url_to_base64
    old_async = image_handling.async_convert_url_to_base64
    litellm.supports_reasoning = Supports(input_value["supports_reasoning"])
    image_handling.convert_url_to_base64 = Fetch(input_value["data_urls"])
    image_handling.async_convert_url_to_base64 = AsyncFetch(input_value["data_urls"])
    try:
        if input_value["surface"] == "invoke":
            config = cast(Config, AmazonBedrockOpenAIConfig())  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_openai_transformation.py#L47-L49
        else:
            config = cast(Config, AmazonBedrockRuntimeChatCompletionsConfig())  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/chat_completions/transformation.py#L262-L264
        return invoke(input_value, config)
    finally:
        litellm.supports_reasoning = old_supports
        image_handling.convert_url_to_base64 = old_fetch
        image_handling.async_convert_url_to_base64 = old_async
