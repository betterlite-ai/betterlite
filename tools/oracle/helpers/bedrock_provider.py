from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Final, Protocol, TypedDict, Unpack, runtime_checkable

import litellm
from litellm import main
from litellm.llms.bedrock.common_utils import BedrockModelInfo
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
    token: str = "session"


@dataclass
class Legacy:
    region_name: str = "us-west-2"

    @property
    def meta(self) -> "Legacy":
        return self

    def _get_credentials(self) -> "Legacy":
        return self

    def get_frozen_credentials(self) -> Credentials:
        return Credentials()


@dataclass
class Context:
    model: str
    custom_llm_provider: str
    request_params: dict[str, JsonValue]
    kwargs: dict[str, list[str]]
    optional_params: dict[str, JsonValue | Legacy] = field(default_factory=dict)
    headers: dict[str, str] = field(default_factory=dict)
    litellm_params: dict[str, str] = field(default_factory=dict)
    messages: list[str] = field(default_factory=list)
    custom_prompt_dict: dict[str, str] = field(default_factory=dict)
    stream: bool = True
    acompletion: bool = True
    timeout: int = 15
    shared_session: str = "shared"
    provider_config: None = None
    model_response: None = None
    logger_fn: None = None
    client: None = None
    logging: None = None
    api_base: str | None = None
    api_key: str | None = None


class Handler(Protocol):
    def completion(self, **kwargs: Unpack[Arguments]) -> JsonValue: ...


class Capture:
    def completion(self, **kwargs: Unpack[Arguments]) -> JsonValue:
        options = kwargs["optional_params"]
        return {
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


@runtime_checkable
class Dispatch(Protocol):
    base_llm_http_handler: Handler
    bedrock_converse_chat_completion: Handler
    openai_like_chat_completion: Handler
    _complete_bedrock: Callable[[Context], JsonValue]
    _complete_bedrock_mantle: Callable[[Context], JsonValue]
    _complete_amazon_nova: Callable[[Context], JsonValue]


TARGET: Final = TypeAdapter(Dispatch, config=ConfigDict(arbitrary_types_allowed=True)).validate_python(main)


def run(input_value: Input) -> JsonValue:
    model, provider = input_value["model"], input_value["provider"]
    if provider == "messages":
        native = BedrockModelInfo.get_bedrock_provider_config_for_messages_api(model)
        return None if native is None else type(native).__name__
    if provider == "config":
        config = ProviderConfigManager.get_provider_chat_config(model=model, provider=litellm.LlmProviders.BEDROCK)
        return type(config).__name__
    context = Context(model, provider, input_value["params"], {"additional_drop_params": input_value["drops"]})
    context.headers["x-merged"] = "value"
    if provider == "legacy":
        context.optional_params.update(aws_bedrock_client=Legacy(), aws_secret_access_key="prior")
    old = TARGET.base_llm_http_handler, TARGET.bedrock_converse_chat_completion, TARGET.openai_like_chat_completion
    TARGET.base_llm_http_handler = TARGET.bedrock_converse_chat_completion = TARGET.openai_like_chat_completion = Capture()
    try:
        if provider == "bedrock_mantle":
            return TARGET._complete_bedrock_mantle(context)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L2173
        if provider == "amazon_nova":
            return TARGET._complete_amazon_nova(context)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L3145
        return TARGET._complete_bedrock(context)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L4178
    finally:
        TARGET.base_llm_http_handler, TARGET.bedrock_converse_chat_completion, TARGET.openai_like_chat_completion = old
