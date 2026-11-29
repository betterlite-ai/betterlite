import os
from datetime import UTC, datetime
from typing import Final, Protocol, TypedDict, runtime_checkable

import httpx
import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.base_llm.chat.transformation import BaseLLMException
from litellm.llms.deepseek.messages.transformation import (
    DeepSeekAnthropicMessagesConfig as DeepSeekMessagesConfig,
)
from litellm.llms.edenai.common_utils import require_api_key
from litellm.llms.minimax.messages.transformation import MinimaxMessagesConfig
from litellm.llms.tencent.messages.transformation import TencentAnthropicMessagesConfig
from litellm.types.router import GenericLiteLLMParams
from litellm.types.utils import CallTypes, LlmProviders
from litellm.utils import ProviderConfigManager
from pydantic import BaseModel, ConfigDict, TypeAdapter
from pydantic import JsonValue as Json

ARBITRARY: ConfigDict = ConfigDict(arbitrary_types_allowed=True)
MANAGED_ENV: Final = (
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_BASE",
    "ANTHROPIC_BASE_URL",
    "DEEPSEEK_API_KEY",
    "DEEPSEEK_ANTHROPIC_API_BASE",
    "DEEPSEEK_API_BASE",
    "TENCENT_API_KEY",
    "TENCENT_ANTHROPIC_API_BASE",
    "TENCENT_API_BASE",
    "MINIMAX_API_KEY",
    "MINIMAX_API_BASE",
    "EDENAI_API_KEY",
    "EDENAI_API_BASE",
)


class Reply(TypedDict):
    body: str
    status: int


class Failure(TypedDict):
    message: str
    status: int


class Input(TypedDict):
    provider: str
    model: str
    messages: list[Json]
    optional_params: dict[str, Json]
    headers: dict[str, Json]
    api_key: str | None
    api_base: str | None
    global_api_key: str | None
    environment: dict[str, str]
    reply: Reply
    error: Failure
    stream: bool


class CallDetails(BaseModel):
    response_cost: Json = None


class RecordedLogging(BaseModel):
    model_call_details: CallDetails


# the steps of a /v1/messages config the helper drives, named as the four host configs spell them
@runtime_checkable
class Config(Protocol):
    @property
    def custom_llm_provider(self) -> str | None: ...

    # ast-grep-ignore: no-long-names
    def validate_anthropic_messages_environment(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/base_llm/anthropic_messages/transformation.py#L23-L32
        self,
        headers: dict[str, Json],
        model: str,
        messages: list[Json],
        optional_params: dict[str, Json],
        litellm_params: dict[str, Json],
        *,
        api_key: str | None,
        api_base: str | None,
    ) -> tuple[dict[str, Json], str | None]: ...

    def get_complete_url(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/base_llm/anthropic_messages/transformation.py#L45-L53
        self,
        api_base: str | None,
        api_key: str | None,
        model: str,
        optional_params: dict[str, Json],
        litellm_params: dict[str, Json],
        *,
        stream: bool | None,
    ) -> str: ...

    # ast-grep-ignore: no-long-names
    def transform_anthropic_messages_request(
        self,
        model: str,
        messages: list[Json],
        optional_params: dict[str, Json],
        litellm_params: GenericLiteLLMParams,
        headers: dict[str, Json],
    ) -> dict[str, Json]: ...

    # ast-grep-ignore: no-long-names
    def transform_anthropic_messages_response(
        self,
        model: str,
        raw_response: httpx.Response,
        logging_obj: Logging,
    ) -> dict[str, Json]: ...

    # ast-grep-ignore: no-long-names
    def should_filter_anthropic_beta_headers(self) -> bool: ...

    def should_strip_billing_metadata(self) -> bool: ...

    def get_error_class(
        self,
        error_message: str,
        status_code: int,
        headers: dict[str, Json],
    ) -> BaseLLMException: ...


def use_environment(environment: dict[str, str], global_api_key: str | None) -> None:
    for name in MANAGED_ENV:
        os.environ.pop(name, None)
    for name, value in environment.items():
        os.environ[name] = value
    litellm.api_key = global_api_key


def selected(input_value: Input) -> tuple[Config, str]:
    found = ProviderConfigManager.get_provider_anthropic_messages_config(
        input_value["model"], LlmProviders(input_value["provider"])
    )
    if found is None:
        raise ValueError(f"no Anthropic messages config for {input_value['provider']}")
    config = TypeAdapter(Config, config=ARBITRARY).validate_python(found)
    return config, found.__class__.__name__


def key_value(input_value: Input) -> str | None:
    provider = input_value["provider"]
    if provider == "deepseek":
        return DeepSeekMessagesConfig.get_api_key(api_key=input_value["api_key"])
    if provider == "tencent":
        return TencentAnthropicMessagesConfig.get_api_key(api_key=input_value["api_key"])
    if provider == "minimax":
        return MinimaxMessagesConfig.get_api_key(api_key=input_value["api_key"])
    if provider == "edenai":
        return require_api_key(input_value["api_key"], input_value["model"])
    raise ValueError(f"no key step for {provider}")


def provider_slug(config: Config) -> str:
    slug = config.custom_llm_provider
    if slug is None:
        raise ValueError("the selected config names no provider")
    return slug


def logging_object() -> Logging:
    return Logging(
        model="claude-sonnet-4-5",
        messages=None,
        stream=False,
        call_type=CallTypes.anthropic_messages,
        start_time=datetime(2026, 1, 1, tzinfo=UTC),
        litellm_call_id="b8580",
        function_id="b8580",
    )


def raw_reply(body: str, status: int) -> httpx.Response:
    response = httpx.Response(
        status_code=status,
        stream=httpx.ByteStream(body.encode()),
        request=httpx.Request("POST", "https://api.example.com/v1/messages"),
    )
    response.read()
    return response


def run(input_value: Input) -> dict[str, Json]:
    use_environment(input_value["environment"], input_value["global_api_key"])
    config, config_name = selected(input_value)
    key = key_value(input_value)
    headers, api_base = config.validate_anthropic_messages_environment(
        input_value["headers"].copy(),
        input_value["model"],
        input_value["messages"],
        input_value["optional_params"],
        {},
        api_key=input_value["api_key"],
        api_base=input_value["api_base"],
    )
    url = config.get_complete_url(
        api_base,
        input_value["api_key"],
        input_value["model"],
        {},
        {},
        stream=input_value["stream"],
    )
    body = config.transform_anthropic_messages_request(
        input_value["model"],
        input_value["messages"],
        dict(input_value["optional_params"]),
        GenericLiteLLMParams(),
        headers,
    )
    reply: dict[str, Json] | None = None
    cost: Json = None
    if not input_value["stream"]:
        logging_obj = logging_object()
        reply = config.transform_anthropic_messages_response(
            input_value["model"],
            raw_reply(input_value["reply"]["body"], input_value["reply"]["status"]),
            logging_obj,
        )
        details = RecordedLogging.model_validate(logging_obj, from_attributes=True)
        cost = details.model_call_details.response_cost
    exception = config.get_error_class(
        input_value["error"]["message"], input_value["error"]["status"], {}
    )
    return {
        "config": config_name,
        "provider": provider_slug(config),
        "key": key,
        "url": url,
        "api_base": api_base,
        "headers": headers,
        "body": body,
        "reply": reply,
        "cost": cost,
        "filters_beta": config.should_filter_anthropic_beta_headers(),
        "strips_billing": config.should_strip_billing_metadata(),
        "error_class": exception.__class__.__name__,
        "error_status": exception.status_code,
    }
