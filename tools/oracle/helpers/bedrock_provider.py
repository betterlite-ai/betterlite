from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Final, Protocol, TypedDict, Unpack, runtime_checkable

import litellm
from litellm import main
from litellm.llms.bedrock.common_utils import BedrockModelInfo
from litellm.types.utils import LlmProviders, ModelResponse
from litellm.utils import ProviderConfigManager
from pydantic import ConfigDict, JsonValue, TypeAdapter


class Input(TypedDict):
    model: str
    provider: str
    drops: list[str]
    params: dict[str, JsonValue]


class Arguments(TypedDict):
    model: str
    api_base: str | None
    optional_params: dict[str, JsonValue]


@dataclass
class Credentials:
    access_key: str = "frozen"
    secret_key: str = ""
    token: str = field(default="session")


@dataclass
class Session:
    get_frozen_credentials: Callable[[], Credentials] = Credentials


@dataclass
class Legacy:
    _get_credentials: Callable[[], Session] = Session
    region_name: str = "us-west-2"

    @property
    def meta(self) -> "Legacy":
        return self


class Completion(Protocol):
    def __call__(self, **kwargs: Unpack[Arguments]) -> ModelResponse: ...


@runtime_checkable
class PublicAPI(Protocol):
    def completion(
        self,
        *,
        model: str,
        messages: list[dict[str, str]],
        extra_headers: dict[str, str],
        additional_drop_params: list[str],
        **params: JsonValue | Legacy,
    ) -> ModelResponse: ...


@runtime_checkable
class Handler(Protocol):
    completion: Completion


@dataclass
class Recorder:
    answer: JsonValue = None

    def capture(self, **kwargs: Unpack[Arguments]) -> ModelResponse:
        options = kwargs["optional_params"]
        self.answer = {
            "model": kwargs["model"],
            "shared": "shared_session" in kwargs,
            "config": "provider_config" in kwargs,
            "extra": "extra_headers" in kwargs,
            "headers": "headers" in kwargs,
            "base": kwargs["api_base"],
            "access": options.get("aws_access_key_id"),
            "secret": options.get("aws_secret_access_key"),
            "token": options.get("aws_session_token"),
            "region": options.get("aws_region_name"),
            "client_left": "aws_bedrock_client" in options,
        }
        return ModelResponse(model=kwargs["model"])


CONFIG: Final = ConfigDict(arbitrary_types_allowed=True)
HANDLER: Final = TypeAdapter(Handler, config=CONFIG)


def run(input_value: Input) -> JsonValue:
    model, provider = input_value["model"], input_value["provider"]
    if provider == "messages":
        native = BedrockModelInfo.get_bedrock_provider_config_for_messages_api(model)
        return None if native is None else type(native).__name__
    if provider == "config":
        config = ProviderConfigManager.get_provider_chat_config(
            model=model, provider=LlmProviders.BEDROCK
        )
        return type(config).__name__
    slug = "bedrock" if provider == "legacy" else provider
    params: dict[str, JsonValue | Legacy] = dict(input_value["params"])
    if provider == "legacy":
        params.update({"aws_bedrock_client": Legacy(), "aws_secret_access_key": "prior"})
    recorder = Recorder()
    handlers = (
        HANDLER.validate_python(main.base_llm_http_handler),
        HANDLER.validate_python(main.bedrock_converse_chat_completion),
        HANDLER.validate_python(main.openai_like_chat_completion),
    )
    originals = [(handler, handler.completion) for handler in handlers]
    try:
        for handler in handlers:
            handler.completion = recorder.capture
        api = TypeAdapter(PublicAPI, config=CONFIG).validate_python(litellm)
        api.completion(
            model=f"{slug}/{model}",
            messages=[{"role": "user", "content": "hello"}],
            extra_headers={"x-merged": "value"},
            additional_drop_params=input_value["drops"],
            **params,
        )
        return recorder.answer
    finally:
        for handler, original in originals:
            handler.completion = original
