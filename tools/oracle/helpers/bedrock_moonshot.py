import logging
from typing import Literal, NotRequired, Protocol, TypedDict, Unpack, cast

import httpx
from litellm.llms.bedrock.chat.invoke_transformations.amazon_moonshot_transformation import (
    AmazonMoonshotConfig,
)
from litellm.llms.bedrock.common_utils import BedrockError
from litellm.types.utils import ModelResponse
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class Request(TypedDict):
    function: Literal["request"]
    model: str
    messages: list[dict[str, JsonValue]]
    options: dict[str, JsonValue]


class MappingCall(TypedDict):
    function: Literal["map"]
    model: str
    requested: dict[str, JsonValue]
    options: dict[str, JsonValue]


class Supported(TypedDict):
    function: Literal["supported"]
    model: str


class Reply(TypedDict):
    function: Literal["reply"]
    body: str


class Failure(TypedDict):
    function: Literal["error"]
    status: int
    message: str
    headers: dict[str, str]


class Warnings(logging.Handler):
    def __init__(self) -> None:
        super().__init__(logging.WARNING)
        self.missing = False

    @override
    def emit(self, record: logging.LogRecord) -> None:
        if "missing `reasoning_content`" in record.getMessage():
            self.missing = True


class Recorder:
    def __init__(self) -> None:
        self.original: JsonValue = None

    def post_call(self, **params: JsonValue) -> None:
        if self.original is not None:
            raise ValueError("duplicate post-call log")
        self.original = params["original_response"]


class ReplyArguments(TypedDict):
    model: str
    raw_response: httpx.Response
    model_response: ModelResponse
    logging_obj: Recorder
    request_data: dict[str, JsonValue]
    messages: list[dict[str, JsonValue]]
    optional_params: dict[str, JsonValue]
    litellm_params: dict[str, JsonValue]
    encoding: None


class Invoke(Protocol):
    @property
    def custom_llm_provider(self) -> str | None: ...

    def get_supported_openai_params(self, model: str) -> list[str]: ...

    def transform_request(
        self,
        model: str,
        messages: list[dict[str, JsonValue]],
        optional_params: dict[str, JsonValue],
        litellm_params: dict[str, JsonValue],
        headers: dict[str, str],
    ) -> dict[str, JsonValue]: ...

    def map_openai_params(
        self,
        non_default_params: dict[str, JsonValue],
        optional_params: dict[str, JsonValue],
        model: str,
        *,
        drop_params: bool,
    ) -> dict[str, JsonValue]: ...

    def transform_response(self, **kwargs: Unpack[ReplyArguments]) -> ModelResponse: ...

    def get_error_class(
        self, error_message: str, status_code: int, headers: httpx.Headers
    ) -> BedrockError: ...


class FunctionCall(TypedDict):
    arguments: str
    name: str | None


class Message(TypedDict):
    role: str
    content: str | None
    function_call: FunctionCall | None
    tool_calls: list[dict[str, JsonValue]] | None
    provider_specific_fields: dict[str, JsonValue] | None
    audio: NotRequired[dict[str, JsonValue]]
    images: NotRequired[list[dict[str, JsonValue]]]
    thinking_blocks: NotRequired[list[JsonValue]]
    annotations: NotRequired[list[JsonValue]]
    reasoning_content: NotRequired[str | None]
    reasoning_items: NotRequired[list[JsonValue]]
    reasoning: NotRequired[str]
    custom: NotRequired[str]


class Choice(TypedDict):
    index: int
    finish_reason: str
    message: Message
    provider_specific_fields: dict[str, JsonValue]
    logprobs: NotRequired[JsonValue]
    flags: NotRequired[list[str]]
    finish_details: NotRequired[str]
    enhancements: NotRequired[dict[str, JsonValue]]


class Usage(TypedDict):
    prompt_tokens: int
    completion_tokens: int
    total_tokens: int


class Answer(TypedDict):
    id: str
    model: str
    created: int
    object: str
    system_fingerprint: str
    usage: Usage
    choices: list[Choice]


def request(config: Invoke, call: Request) -> JsonValue:
    logger = logging.getLogger("LiteLLM")
    warnings = Warnings()
    previous_level = logger.level
    logger.addHandler(warnings)
    logger.setLevel(logging.WARNING)
    try:
        body = config.transform_request(
            call["model"], call["messages"], call["options"],
            {"custom_llm_provider": "bedrock"}, {"x-request-id": "fixture"},
        )
    finally:
        logger.removeHandler(warnings)
        logger.setLevel(previous_level)
    return {"body": body, "provider": config.custom_llm_provider, "warned": warnings.missing}


def reply(config: Invoke, body: str) -> JsonValue:
    log = Recorder()
    response = config.transform_response(
        model="kimi",
        raw_response=httpx.Response(200, content=body.encode()),
        model_response=ModelResponse(id="seed", created=10),
        logging_obj=log,
        request_data={},
        messages=[],
        optional_params={},
        litellm_params={},
        encoding=None,
    )
    if log.original != body:
        raise ValueError("missing raw response log")
    answer = TypeAdapter(Answer).validate_json(response.model_dump_json())
    return TypeAdapter(JsonValue).validate_python(answer)


def run(call: Request | MappingCall | Supported | Reply | Failure) -> JsonValue:
    config = cast("Invoke", AmazonMoonshotConfig())  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_moonshot_transformation.py#L55-L57
    if call["function"] == "request":
        return request(config, call)
    if call["function"] == "supported":
        names = config.get_supported_openai_params(call["model"])
        return TypeAdapter(JsonValue).validate_python(names)
    if call["function"] == "map":
        return config.map_openai_params(
            call["requested"], call["options"], call["model"], drop_params=False
        )
    if call["function"] == "reply":
        return reply(config, call["body"])
    error = config.get_error_class(call["message"], call["status"], httpx.Headers(call["headers"]))
    headers: dict[str, JsonValue] = {
        key: error.response.headers[key] for key in call["headers"]
    }
    return {
        "status": error.status_code,
        "headers": headers,
        "message": error.message,
        "synthesized": error.status_code_is_synthesized,
    }
