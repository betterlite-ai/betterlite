import asyncio
from decimal import Decimal
from types import SimpleNamespace
from typing import Final, Literal, NotRequired, TypeAlias, TypedDict

import litellm
import litellm.files.main as files_main
from litellm.batches import batch_utils
from litellm.batches.batch_utils import BatchCostUsageResult, batch_cost_is_final
from openai.types import Batch, BatchRequestCounts
from pydantic import JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
Provider: TypeAlias = Literal["openai", "azure", "vertex_ai", "hosted_vllm", "anthropic", "mistral"]
BatchStatus: TypeAlias = Literal[
    "validating",
    "failed",
    "in_progress",
    "finalizing",
    "completed",
    "expired",
    "cancelling",
    "cancelled",
]


class Counts(TypedDict):
    total: int
    completed: int


class BatchView(TypedDict):
    status: BatchStatus
    output_file_id: NotRequired[str | None]
    error_file_id: NotRequired[str | None]
    request_counts: NotRequired[Counts | None]


class FileView(TypedDict):
    file_id: str
    content: str


class FileCall(TypedDict):
    file_id: str
    custom_llm_provider: str
    credentials: dict[str, JsonValue]


class Input(TypedDict):
    batch: BatchView
    provider: Provider
    model_name: NotRequired[str | None]
    model_info: NotRequired[dict[str, JsonValue] | None]
    litellm_params: NotRequired[dict[str, JsonValue] | None]
    disable_output_transformation: bool
    files: NotRequired[list[FileView]]


class MissingFileError(Exception):
    pass


class ScriptedFiles:
    def __init__(self, contents: dict[str, str], calls: list[FileCall]) -> None:
        self._contents = contents
        self._calls = calls

    async def afile_content(
        self,
        file_id: str,
        custom_llm_provider: str,
        **credentials: JsonValue,
    ) -> SimpleNamespace:
        self._calls.append(
            {
                "file_id": file_id,
                "custom_llm_provider": custom_llm_provider,
                "credentials": dict(credentials),
            }
        )
        content = self._contents.get(file_id)
        if content is None:
            raise MissingFileError(file_id)
        return SimpleNamespace(content=content.encode())


def _decimal_str(value: float) -> str:
    # Cases keep every computed value to a short exact product, so repr carries the decimal digits.
    normalized = Decimal(repr(value)).normalize()
    return format(normalized, "f")


def _batch(view: BatchView) -> Batch:
    counts = view.get("request_counts")
    request_counts = (
        None
        if counts is None
        else BatchRequestCounts(completed=counts["completed"], failed=0, total=counts["total"])
    )
    return Batch(
        id="batch_1",
        object="batch",
        endpoint="/v1/chat/completions",
        completion_window="24h",
        created_at=0,
        input_file_id="file-input",
        status=view["status"],
        output_file_id=view.get("output_file_id"),
        error_file_id=view.get("error_file_id"),
        request_counts=request_counts,
    )


def _result_value(result: BatchCostUsageResult) -> dict[str, JsonValue]:
    usage: dict[str, JsonValue] = {
        "prompt_tokens": result.usage.prompt_tokens,
        "completion_tokens": result.usage.completion_tokens,
        "total_tokens": result.usage.total_tokens,
    }
    return {
        "cost": _decimal_str(result.cost),
        "prompt_cost": _decimal_str(result.prompt_cost),
        "completion_cost": _decimal_str(result.completion_cost),
        "usage": usage,
        "models": list(result.models),
        "successful_requests": result.successful_requests,
        "failed_requests": result.failed_requests,
    }


async def _handle(
    batch: Batch,
    provider: Provider,
    model_name: str | None,
    params: dict[str, JsonValue] | None,
    info: dict[str, JsonValue] | None,
) -> BatchCostUsageResult:
    return await batch_utils._handle_completed_batch(batch, provider, model_name, params, info)  # type: ignore[arg-type]  # noqa: SLF001  # pyright: ignore[reportArgumentType, reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/batches/batch_utils.py#L98-L161


def _payload(result: JsonValue, calls: list[FileCall], *, final: bool) -> JsonValue:
    body: dict[str, JsonValue] = {
        "final": final,
        "result": result,
        "fetches": JSON.validate_python(calls),
    }
    return JSON.validate_python(body)


def run(input_value: Input) -> JsonValue:
    calls: list[FileCall] = []
    contents: dict[str, str] = {}
    files = input_value.get("files")
    if files is not None:
        for file in files:
            contents[file["file_id"]] = file["content"]
    batch = _batch(input_value["batch"])
    litellm.disable_vertex_batch_output_transformation = input_value[
        "disable_output_transformation"
    ]
    files_main.afile_content = ScriptedFiles(contents, calls).afile_content
    if not batch_cost_is_final(batch):
        return _payload(None, calls, final=False)
    result = asyncio.run(
        _handle(
            batch,
            input_value["provider"],
            input_value.get("model_name"),
            input_value.get("litellm_params"),
            input_value.get("model_info"),
        )
    )
    return _payload(_result_value(result), calls, final=True)
