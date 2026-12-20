import json
import os
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from functools import partial
from typing import Final, Literal, Protocol, TypedDict, Unpack, runtime_checkable
from uuid import UUID

import httpx
import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.bedrock.chat.agentcore import transformation
from litellm.llms.bedrock.common_utils import BedrockError, BedrockModelInfo
from litellm.llms.custom_httpx.http_handler import HTTPHandler
from litellm.types.utils import LlmProviders, ModelResponse, ModelResponseStream
from litellm.utils import ProviderConfigManager
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter, ValidationError

from bedrock_services_claude_platform.operations import NATIVE_TRANSFORM, NATIVE_VALIDATE
from bedrock_services_claude_platform.types import (
    AUTHENTICATION_ERROR,
    CHUNK_VIEW,
    ChatTransformer,
    ChatValidator,
)
from bedrock_services_claude_platform.views import captured_warnings
from bedrock_services_passthrough import logging_fixture
from bedrock_signing import clock

os.environ["LITELLM_RUST"] = "false"
litellm.suppress_debug_info = True


class Input(TypedDict):
    model: str
    surface: Literal["chat", "messages", "stream"]
    key: str | None
    headers: dict[str, str]
    params: dict[str, JsonValue]
    media: str
    body: str


class ResponseArgs(TypedDict):
    model: str
    raw_response: httpx.Response
    model_response: ModelResponse
    logging_obj: Logging
    request_data: dict[str, JsonValue]
    messages: list[JsonValue]
    optional_params: dict[str, JsonValue]
    litellm_params: dict[str, JsonValue]
    encoding: None


class StreamArgs(TypedDict):
    model: str
    custom_llm_provider: str
    logging_obj: Logging
    api_base: str
    headers: dict[str, str]
    data: dict[str, JsonValue]
    messages: list[JsonValue]
    client: HTTPHandler
    signed_json_body: bytes | None
    litellm_params: dict[str, JsonValue]


@dataclass(frozen=True)
class Ids:
    uuid4: Callable[[], UUID]


@runtime_checkable
class StreamModule(Protocol):
    uuid: Ids


class Wrapper(Protocol):
    completion_stream: Iterable[ModelResponseStream]


@runtime_checkable
class Signing(Protocol):
    def get_complete_url(
        self, base: None, key: str | None, model: str,
        params: dict[str, JsonValue], extra: dict[str, JsonValue], /,
    ) -> str: ...

    def sign_request(
        self, headers: dict[str, str], params: dict[str, JsonValue],
        data: dict[str, JsonValue], url: str, key: str | None, /,
    ) -> tuple[dict[str, str], bytes | None]: ...


@runtime_checkable
class Chat(Signing, Protocol):
    validate_environment: ChatValidator
    transform_request: ChatTransformer

    def should_fake_stream(self, model: str, *, stream: bool) -> bool: ...

    def transform_response(self, **kwargs: Unpack[ResponseArgs]) -> ModelResponse: ...

    def get_sync_custom_stream_wrapper(self, **kwargs: Unpack[StreamArgs]) -> Wrapper: ...


class Message(TypedDict):
    content: str


class Choice(TypedDict):
    message: Message
    finish_reason: str


class Reply(TypedDict):
    choices: list[Choice]


class Status(BaseModel):
    status_code: int


class WarningRecord(TypedDict):
    params: list[str]


CONFIG: Final = ConfigDict(arbitrary_types_allowed=True)
SIGNER: Final = TypeAdapter(Signing, config=CONFIG)
CHAT: Final = TypeAdapter(Chat, config=CONFIG)
WIRE: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
REPLY: Final = TypeAdapter(Reply)
WARNING: Final = TypeAdapter(WarningRecord)
HEADERS: Final = (
    "x-api-key", "anthropic-version", "anthropic-workspace-id",
    "x-amzn-bedrock-agentcore-runtime-session-id",
)


@dataclass
class Fixture:
    row: Input
    sent: JsonValue = None
    streaming: bool = False

    def handle(self, request: httpx.Request) -> httpx.Response:
        headers = dict(request.headers.items())
        auth = headers.get("authorization")
        service = auth.split("/")[-2] if auth and "/" in auth else None
        self.sent = {
            "url": str(request.url),
            "service": service,
            "jwt": auth == "Bearer fixture",
            "body": WIRE.validate_json(request.content),
            "headers": [headers.get(name) for name in HEADERS],
            "stream": self.streaming,
        }
        media, body = self.row["media"], self.row["body"]
        binary = media == "application/vnd.amazon.eventstream"
        raw = bytes.fromhex(body) if binary else body.encode()
        return httpx.Response(200, headers={"content-type": media}, content=raw)


@dataclass
class Request:
    model: str
    chat: Chat | None
    data: dict[str, JsonValue]
    headers: dict[str, str]
    messages: list[JsonValue]
    url: str
    signed: bytes | None
    warnings: list[JsonValue]


def prepare(row: Input) -> Request:
    model, key, params = row["model"], row["key"], row["params"]
    messages: list[JsonValue] = [{"role": "user", "content": "hello"}]
    config: Signing
    chat: Chat | None = None
    with captured_warnings() as entries:
        if row["surface"] == "messages":
            config = SIGNER.validate_python(
                BedrockModelInfo.get_bedrock_provider_config_for_messages_api(model)
            )
            headers, _base = NATIVE_VALIDATE(
                headers=row["headers"], model=model, messages=messages,
                optional_params=params, litellm_params={}, api_key=key,
            )
            data = NATIVE_TRANSFORM(model, messages, params, {}, headers)
        else:
            chat = CHAT.validate_python(
                ProviderConfigManager.get_provider_chat_config(
                    model=model, provider=LlmProviders.BEDROCK
                )
            )
            config = chat
            model = BedrockModelInfo.get_claude_platform_model(model)
            headers = chat.validate_environment(
                headers=row["headers"], model=model, messages=messages,
                optional_params=params, litellm_params={}, api_key=key,
            )
            data = chat.transform_request(
                model=model, messages=messages, optional_params=params,
                litellm_params={}, headers=headers,
            )
    options = dict(params)
    options["aws_region_name"] = "us-east-1"
    url = config.get_complete_url(None, key, model, options, {})
    options["aws_access_key_id"] = os.environ["AWS_ACCESS_KEY_ID"]
    options["aws_secret_access_key"] = os.environ["AWS_SECRET_ACCESS_KEY"]
    with clock(0):
        outbound, signed = config.sign_request(headers, options, data, url, key)
    warnings: list[JsonValue] = [
        list[JsonValue](WARNING.validate_python(entry)["params"]) for entry in entries
    ]
    return Request(model, chat, data, outbound, messages, url, signed, warnings)


def execute(fixture: Fixture, client: httpx.Client) -> JsonValue:
    row = fixture.row
    request = prepare(row)
    config = request.chat
    stream = row["surface"] == "stream"
    fake = (
        stream and config is not None and config.should_fake_stream(request.model, stream=stream)
    )
    fixture.streaming = stream and not fake
    if fixture.streaming and config is not None:
        wrapper = config.get_sync_custom_stream_wrapper(
            model=request.model, custom_llm_provider="bedrock",
            logging_obj=logging_fixture(request.model), api_base=request.url,
            headers=request.headers, data=request.data, messages=request.messages,
            client=HTTPHandler(client=client), signed_json_body=request.signed, litellm_params={},
        )
        chunks: list[JsonValue] = []
        for chunk in wrapper.completion_stream:
            part = CHUNK_VIEW.validate_json(chunk.model_dump_json())["choices"][0]
            chunks.append([part["delta"]["content"], part["finish_reason"]])
        return chunks
    content = request.signed if request.signed is not None else json.dumps(request.data).encode()
    response = client.post(request.url, headers=request.headers, content=content)
    if config is None:
        return {"message": response.text, "warnings": request.warnings}
    reply = config.transform_response(
        model=request.model, raw_response=response,
        model_response=ModelResponse(id="chatcmpl-fixture", created=1),
        logging_obj=logging_fixture(request.model), request_data=request.data,
        messages=request.messages, optional_params=row["params"], litellm_params={}, encoding=None,
    )
    if fake:
        return {"fake": True}
    choice = REPLY.validate_json(reply.model_dump_json())["choices"][0]
    return {
        "content": choice["message"]["content"], "finish": choice["finish_reason"],
        "warnings": request.warnings,
    }


def run(input_value: Input) -> JsonValue:
    fixture = Fixture(input_value)
    module = TypeAdapter(StreamModule, config=CONFIG).validate_python(transformation)
    original = module.uuid
    result: JsonValue
    try:
        module.uuid = Ids(partial(UUID, int=0))
        with httpx.Client(transport=httpx.MockTransport(fixture.handle)) as client:
            result = execute(fixture, client)
    except (AUTHENTICATION_ERROR, BedrockError) as error:
        result = {"error": Status.model_validate(error, from_attributes=True).status_code}
    except ValidationError:
        raise
    except ValueError:
        result = {"error": None}
    finally:
        module.uuid = original
    return {"request": fixture.sent, "result": result}
