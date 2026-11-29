import datetime
from typing import Final, NotRequired, TypedDict

from litellm.proxy.rag_endpoints.endpoints import _build_file_metadata_entry  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/rag_endpoints/endpoints.py#L205-L254
from pydantic import JsonValue, TypeAdapter

ENTRY: Final = TypeAdapter(dict[str, JsonValue])


class FileInput(TypedDict):
    filename: str
    size: int
    content_type: str


class Input(TypedDict):
    file_id: NotRequired[JsonValue]
    file: NotRequired[FileInput]
    file_url: NotRequired[str]


def run(input_value: Input) -> dict[str, JsonValue]:
    file = input_value.get("file")
    file_data: tuple[str, bytes, str] | None = None
    if file is not None:
        file_data = (file["filename"], b"a" * file["size"], file["content_type"])
    entry = dict(
        _build_file_metadata_entry(
            response={"file_id": input_value.get("file_id")},
            file_data=file_data,
            file_url=input_value.get("file_url"),
        )
    )
    ingested_at = entry.pop("ingested_at")
    if not isinstance(ingested_at, str):
        raise ValueError("ingested_at is not a string")
    moment = datetime.datetime.fromisoformat(ingested_at)
    if moment.utcoffset() != datetime.timedelta(0):
        raise ValueError("ingested_at is not UTC")
    return ENTRY.validate_python(entry)
