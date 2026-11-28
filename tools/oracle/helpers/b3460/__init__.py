import asyncio
from typing import Final, Literal, NotRequired, TypeAlias, TypedDict

import litellm
import openai
from litellm.rag.ingestion.base_ingestion import BaseRAGIngestion
from litellm.rag.main import INGESTION_REGISTRY
from litellm.types.rag import (
    OpenAIVectorStoreOptions,
    RAGIngestOCROptions,
    RAGIngestOptions,
    RAGIngestResponse,
)
from pydantic import JsonValue
from typing_extensions import override

litellm.suppress_debug_info = True


class FileData(TypedDict):
    filename: str
    content_hex: str
    content_type: str


class FileValues(TypedDict, total=False):
    filename: str
    content: str
    content_type: str


class Script(TypedDict, total=False):
    ocr_text: str
    ocr_fail: str
    chunks: list[str]
    embeddings: list[list[float]]
    embed_fail: str
    vector_store_id: str
    file_id: str
    store_fail: str


class PipelineInput(TypedDict):
    mode: Literal["pipeline"]
    provider: str
    supports_existing_file_id: bool
    ocr_configured: bool
    file_data: NotRequired[FileData | None]
    file_id: NotRequired[str | None]
    script: NotRequired[Script]


class FileObjectInput(TypedDict):
    mode: Literal["file_object"]
    file: NotRequired[FileValues | None]
    file_data: NotRequired[FileData | None]


Input: TypeAlias = PipelineInput | FileObjectInput

Sample: TypeAlias = tuple[str, bytes, str]

RECORDED: Final[list[Sample | None]] = []


class RecordingUploadIngestion(BaseRAGIngestion):
    @override
    async def upload(
        self,
        file_data: Sample | None = None,
        file_url: str | None = None,
        file_id: str | None = None,
    ) -> tuple[str | None, bytes | None, str | None, str | None]:
        del file_url, file_id
        RECORDED.append(file_data)
        return (None, None, None, None)

    @override
    async def store(
        self,
        file_content: bytes | None,
        filename: str | None,
        content_type: str | None,
        chunks: list[str],
        embeddings: list[list[float]] | None,
        existing_file_id: str | None = None,
    ) -> tuple[str | None, str | None]:
        del file_content, filename, content_type, chunks, embeddings, existing_file_id
        return (None, None)


class ScriptedIngestion(BaseRAGIngestion):
    def __init__(
        self,
        options: RAGIngestOptions,
        script: Script,
        *,
        supports_existing_file_id: bool,
    ) -> None:
        super().__init__(ingest_options=options, router=None)
        self.script = script
        self.supports_existing_file_id = supports_existing_file_id
        self.calls: list[JsonValue] = []

    @override
    async def ocr(self, file_content: bytes | None, content_type: str | None) -> str | None:
        self.calls.append(
            {
                "step": "ocr",
                "file_content_hex": None if file_content is None else file_content.hex(),
                "content_type": content_type,
            }
        )
        failure = self.script.get("ocr_fail")
        if failure is not None:
            raise RuntimeError(failure)
        return self.script.get("ocr_text")

    @override
    def chunk(
        self,
        text: str | None,
        file_content: bytes | None,
        ocr_was_used: bool,
    ) -> list[str]:
        self.calls.append(
            {
                "step": "chunk",
                "text": text,
                "file_content_hex": None if file_content is None else file_content.hex(),
                "ocr_was_used": ocr_was_used,
            }
        )
        chunks = self.script.get("chunks")
        return [] if chunks is None else chunks

    @override
    async def embed(self, chunks: list[str]) -> list[list[float]] | None:
        self.calls.append({"step": "embed", "chunks": list(chunks)})
        failure = self.script.get("embed_fail")
        if failure is not None:
            raise RuntimeError(failure)
        return self.script.get("embeddings")

    @override
    async def store(
        self,
        file_content: bytes | None,
        filename: str | None,
        content_type: str | None,
        chunks: list[str],
        embeddings: list[list[float]] | None,
        existing_file_id: str | None = None,
    ) -> tuple[str | None, str | None]:
        self.calls.append(
            {
                "step": "store",
                "file_content_hex": None if file_content is None else file_content.hex(),
                "filename": filename,
                "content_type": content_type,
                "chunks": list(chunks),
                "embeddings": None
                if embeddings is None
                else [list(vector) for vector in embeddings],
                "existing_file_id": existing_file_id,
            }
        )
        failure = self.script.get("store_fail")
        if failure is not None:
            raise RuntimeError(failure)
        return (self.script.get("vector_store_id"), self.script.get("file_id"))


class OpenAIRAGIngestion(ScriptedIngestion):
    pass


class BedrockRAGIngestion(ScriptedIngestion):
    pass


class GeminiRAGIngestion(ScriptedIngestion):
    pass


class S3VectorsRAGIngestion(ScriptedIngestion):
    pass


class VertexAIRAGIngestion(ScriptedIngestion):
    pass


PROVIDERS: Final[dict[str, type[ScriptedIngestion]]] = {
    "openai": OpenAIRAGIngestion,
    "bedrock": BedrockRAGIngestion,
    "gemini": GeminiRAGIngestion,
    "s3_vectors": S3VectorsRAGIngestion,
    "vertex_ai": VertexAIRAGIngestion,
}


def pipeline_options(ocr_configured: bool) -> RAGIngestOptions:
    options = RAGIngestOptions(vector_store=OpenAIVectorStoreOptions(custom_llm_provider="openai"))
    if ocr_configured:
        options["ocr"] = RAGIngestOCROptions(model="mistral/mistral-ocr-latest")
    return options


def pipeline_for(input_value: PipelineInput) -> JsonValue:
    script = input_value.get("script")
    if script is None:
        script = Script()
    ingestion = PROVIDERS[input_value["provider"]](
        pipeline_options(input_value["ocr_configured"]),
        script,
        supports_existing_file_id=input_value["supports_existing_file_id"],
    )
    data = input_value.get("file_data")
    file_data: Sample | None = None
    if data is not None:
        file_data = (data["filename"], bytes.fromhex(data["content_hex"]), data["content_type"])
    try:
        response = asyncio.run(
            ingestion.ingest(
                file_data=file_data,
                file_url=None,
                file_id=input_value.get("file_id"),
            )
        )
    except ValueError as error:
        return {
            "raised": {"kind": type(error).__name__, "status": None, "message": str(error)},
            "calls": ingestion.calls,
        }
    return {
        "response": {
            "id_prefixed": response["id"].startswith("ingest_"),
            "status": response["status"],
            "vector_store_id": response["vector_store_id"],
            "file_id": response.get("file_id"),
            "error": response.get("error"),
        },
        "calls": ingestion.calls,
    }


def file_values(values: FileValues) -> dict[str, str]:
    file: dict[str, str] = {}
    if "filename" in values:
        file["filename"] = values["filename"]
    if "content" in values:
        file["content"] = values["content"]
    if "content_type" in values:
        file["content_type"] = values["content_type"]
    return file


def file_object_for(input_value: FileObjectInput) -> JsonValue:
    RECORDED.clear()
    INGESTION_REGISTRY["openai"] = RecordingUploadIngestion
    values = input_value.get("file")
    file_arg: dict[str, str] | None = None
    if values is not None:
        file_arg = file_values(values)
    data = input_value.get("file_data")
    data_arg: Sample | None = None
    if data is not None:
        data_arg = (data["filename"], bytes.fromhex(data["content_hex"]), data["content_type"])
    try:
        _response: RAGIngestResponse = litellm.ingest(
            ingest_options=pipeline_options(False),
            file=file_arg,
            file_data=data_arg,
        )
    except openai.APIConnectionError as error:
        return {"raised": {"kind": type(error).__name__, "status": 500}}
    recorded = RECORDED[0]
    if recorded is None:
        return {"file_data": None}
    filename, content, content_type = recorded
    return {
        "file_data": {
            "filename": filename,
            "content_hex": content.hex(),
            "content_type": content_type,
        }
    }


def run(input_value: Input) -> JsonValue:
    match input_value["mode"]:
        case "pipeline":
            return pipeline_for(input_value)
        case "file_object":
            return file_object_for(input_value)
