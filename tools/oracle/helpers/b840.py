import asyncio
from typing import NotRequired

from litellm.proxy._types import ProxyException
from litellm.proxy.management_endpoints.model_management_endpoints import (
    AutoRouterClassifierPromptPreviewRequest as PreviewPromptRequest,
)
from litellm.proxy.management_endpoints.model_management_endpoints import (
    get_auto_router_classifier_default_prompt,
    preview_auto_router_classifier_prompt,
)
from litellm.router_strategy.complexity_router.config import (
    DEFAULT_CLASSIFIER_CONTEXT_WINDOW_SIZE as DEFAULT_WINDOW_SIZE,
)
from litellm.router_strategy.complexity_router.config import (
    ClassificationRubric,
)
from pydantic import ValidationError
from typing_extensions import TypedDict


class Definition(TypedDict):
    name: NotRequired[str]
    description: NotRequired[str | None]


class PostBody(TypedDict, total=False):
    tier_definitions: list[Definition] | None
    tier_labels: dict[str, str] | None
    classification_rubric: str | None
    context_window_size: int
    classification_prompt: str | None
    classification_examples: str | None


class Input(TypedDict, total=False):
    transport: str
    context_window_size: int | None
    tier_labels: str | None
    classification_rubric: str | None
    body: PostBody | None


class Failure(TypedDict):
    type: str
    param: str | None
    code: str


class Output(TypedDict):
    prompt: str | None
    failure: Failure | None


def _get_prompt(input_value: Input) -> str:
    window = input_value.get("context_window_size")
    rubric_text = input_value.get("classification_rubric")
    rubric = None if rubric_text is None else ClassificationRubric(rubric_text)
    response = asyncio.run(
        get_auto_router_classifier_default_prompt(
            context_window_size=(DEFAULT_WINDOW_SIZE if window is None else window),
            tier_labels=input_value.get("tier_labels"),
            classification_rubric=rubric,
        )
    )
    return response.system_prompt


def _post_prompt(input_value: Input) -> str:
    body = input_value.get("body")
    request = PreviewPromptRequest.model_validate(PostBody() if body is None else body)
    response = asyncio.run(preview_auto_router_classifier_prompt(request))
    return response.system_prompt


def run(input_value: Input) -> Output:
    try:
        if input_value.get("transport") == "get":
            prompt = _get_prompt(input_value)
        else:
            prompt = _post_prompt(input_value)
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return {
            "prompt": None,
            "failure": {"type": error.type, "param": error.param, "code": error.code},
        }
    except ValidationError:
        return {
            "prompt": None,
            "failure": {"type": "validation_error", "param": None, "code": "422"},
        }
    return {"prompt": prompt, "failure": None}
