from typing import Literal, NotRequired, TypedDict

from litellm.batches.batch_utils import batch_cost_is_final
from openai.types import Batch, BatchRequestCounts

BatchStatus = Literal[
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


class Input(TypedDict):
    status: BatchStatus
    output_file_id: NotRequired[str | None]
    request_counts: NotRequired[Counts | None]


def run(input_value: Input) -> bool:
    counts = input_value.get("request_counts")
    batch = Batch(
        id="batch_1",
        completion_window="24h",
        created_at=0,
        endpoint="/v1/chat/completions",
        input_file_id="file-input",
        object="batch",
        status=input_value["status"],
        output_file_id=input_value.get("output_file_id"),
        request_counts=None
        if counts is None
        else BatchRequestCounts(completed=counts["completed"], failed=0, total=counts["total"]),
    )
    return batch_cost_is_final(batch)
