import asyncio
import importlib.util
import inspect
from contextlib import closing
from pathlib import Path
from types import FunctionType, ModuleType
from typing import Final, TypeAlias

import assistant_server
import batch_server
import file_server
import pytest
import test_containers_crud
import test_decisions
import test_evals_calls
import test_file_calls
import test_fine_tuning
import test_passthrough
import test_rag
import test_realtime
import test_search_ocr
import test_skills
import test_videos_calls
import tuning_server
import vector_files_server
import vector_server
from pydantic import TypeAdapter
from typing_extensions import TypedDict

import betterlite
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite.assistants.main import aget_assistants, get_assistants
from betterlite.batches.main import acreate_batch, create_batch
from betterlite.containers.main import acreate_container
from betterlite.decisions.main import decisions
from betterlite.evals.main import alist_evals, create_eval
from betterlite.exceptions import APIConnectionError
from betterlite.files._content import HttpxBinaryResponseContent
from betterlite.files.main import (
    FileContentStreamingResponse,
    acreate_file,
    create_file,
    file_content_streaming,
)
from betterlite.files.types import FileContentStreamingResult
from betterlite.fine_tuning.main import acreate_fine_tuning_job, create_fine_tuning_job
from betterlite.ocr.dispatch import aocr, ocr
from betterlite.passthrough.main import allm_passthrough_route, llm_passthrough_route
from betterlite.rag.main import aingest, aquery
from betterlite.realtime_api.main import acreate_realtime_client_secret
from betterlite.sandbox.main import acreate_sandbox
from betterlite.search.main import asearch, search
from betterlite.skills.main import alist_skills, create_skill
from betterlite.systemone.main import systemone
from betterlite.types.videos.utils import extract_original_video_id
from betterlite.vector_store_files.main import (
    alist as vector_file_list,
)
from betterlite.vector_store_files.main import (
    create as vector_file_create,
)
from betterlite.vector_stores.main import (
    acreate as vector_store_acreate,
)
from betterlite.vector_stores.main import (
    create as vector_store_create,
)
from betterlite.videos.main import avideo_list

FAMILIES: Final[tuple[str, ...]] = (
    "files",
    "batches",
    "fine_tuning",
    "vector_stores",
    "vector_store_files",
    "assistants",
    "containers",
    "videos",
    "skills",
    "evals",
    "search",
    "ocr",
    "rag",
    "realtime_api",
    "passthrough",
    "decisions",
    "systemone",
    "sandbox",
)
PACKAGE: Final = Path(inspect.getfile(betterlite)).parent
# litellm.sandbox's lazy __getattr__ exports, which inspect.getmembers never sees
SANDBOX_LAZY_EXPORTS: Final[tuple[str, ...]] = ("local", "docker")
SANDBOX_HARNESS_GAP: Final = (
    "the harness sandbox lives in betterlite-harness, which B3519 and B4833 own, "
    "and the Python package does not re-export it"
)
NOT_PORTED: Final[dict[str, str]] = {
    "realtime_api.main: vertex_access_token_resolver": (
        "only LiteLLM's proxy websocket relay and proxy health check call it, "
        "and the wheel has no proxy"
    ),
    "sandbox: local": SANDBOX_HARNESS_GAP,
    "sandbox: docker": SANDBOX_HARNESS_GAP,
}
SEARCH_RESULT_URL: Final = "https://example.test/first"
OCR_MARKDOWN: Final = "native OCR response"


class VideoRow(TypedDict):
    id: str


class VideoPage(TypedDict):
    data: list[VideoRow]


class VectorFileRow(TypedDict):
    id: str


class VectorFilePage(TypedDict):
    data: list[VectorFileRow]


class DecisionView(TypedDict):
    model: str


class SystemOneAnswer(TypedDict):
    noul: float


class SystemOneAnswers(TypedDict):
    greeting: SystemOneAnswer


class SystemOneView(TypedDict):
    answers: SystemOneAnswers


VIDEO_PAGE: Final[TypeAdapter[VideoPage]] = TypeAdapter(VideoPage)
VECTOR_FILE_PAGE: Final[TypeAdapter[VectorFilePage]] = TypeAdapter(VectorFilePage)
DECISION_VIEW: Final[TypeAdapter[DecisionView]] = TypeAdapter(DecisionView)
SYSTEMONE_VIEW: Final[TypeAdapter[SystemOneView]] = TypeAdapter(SystemOneView)

SurfacePair: TypeAlias = tuple[str, dict[str, FunctionType], dict[str, FunctionType]]


def public_functions(module: ModuleType) -> dict[str, FunctionType]:
    members: list[tuple[str, FunctionType]] = inspect.getmembers(module, inspect.isfunction)
    return {name: value for name, value in members if not name.startswith("_")}


def own_functions(module: ModuleType) -> dict[str, FunctionType]:
    return {
        name: value
        for name, value in public_functions(module).items()
        if value.__module__ == module.__name__
    }


def level_pairs(family: str) -> list[SurfacePair]:
    reference = importlib.import_module(f"litellm.{family}")
    ours = importlib.import_module(f"betterlite.{family}")
    reference_functions = public_functions(reference)
    if family == "sandbox":
        harness = importlib.import_module("litellm.harness.sandbox")
        reference_functions |= {
            name: value
            for name, value in public_functions(harness).items()
            if name in SANDBOX_LAZY_EXPORTS
        }
    pairs: list[SurfacePair] = [(family, reference_functions, public_functions(ours))]
    if importlib.util.find_spec(f"litellm.{family}.main") is not None:
        reference_main = importlib.import_module(f"litellm.{family}.main")
        ours_main = importlib.import_module(f"betterlite.{family}.main")
        pairs.append(
            (f"{family}.main", own_functions(reference_main), public_functions(ours_main))
        )
    return pairs


def call_files() -> str:
    with test_file_calls.FileCallServer() as server:
        made = asyncio.run(acreate_file(
            file=test_file_calls.PAYLOAD, purpose="batch",
            api_base=server.url, api_key=test_file_calls.GOOD_KEY))
    return made.id


def call_batches() -> str:
    with batch_server.BatchServer() as server:
        made = asyncio.run(acreate_batch(
            completion_window=batch_server.WINDOW, endpoint=batch_server.ENDPOINT,
            input_file_id=batch_server.INPUT_FILE_ID, model=batch_server.MODEL,
            api_base=server.url, api_key=batch_server.GOOD_KEY))
    return made.id


def call_fine_tuning() -> str:
    with tuning_server.TuningServer() as server:
        job = asyncio.run(acreate_fine_tuning_job(
            model=test_fine_tuning.MODEL, training_file=test_fine_tuning.TRAINING_FILE,
            api_base=server.url, api_key=tuning_server.GOOD_KEY))
    return job.id


def call_vector_stores() -> str | None:
    with vector_server.VectorServer() as server:
        store = asyncio.run(vector_store_acreate(
            name=vector_server.STORE_NAME,
            api_base=server.url, api_key=vector_server.GOOD_KEY))
    return store.get("id")


def call_vector_store_files() -> list[str]:
    with vector_files_server.VectorFilesServer() as server:
        listed = asyncio.run(vector_file_list(
            vector_store_id=vector_files_server.STORE_ID,
            api_base=server.url, api_key=vector_files_server.GOOD_KEY))
    return [row["id"] for row in VECTOR_FILE_PAGE.validate_python(listed)["data"]]


def call_assistants() -> str:
    with assistant_server.AssistantServer() as server:
        page = asyncio.run(aget_assistants(
            "openai", api_key=assistant_server.GOOD_KEY, api_base=server.url))
    return page.data[0].id


def call_containers() -> str:
    with closing(test_containers_crud.ContainerServer()) as server:
        return asyncio.run(acreate_container(
            name=test_containers_crud.CONTAINER_NAME,
            expires_after=test_containers_crud.EXPIRES_AFTER,
            file_ids=test_containers_crud.OUR_FILE_IDS,
            api_base=f"{server.url}{test_containers_crud.API_BASE_PATH}",
            api_key=test_containers_crud.GOOD_KEY)).id


def call_videos() -> str:
    with closing(test_videos_calls.VideoServer()) as server:
        answer = asyncio.run(avideo_list(
            after=test_videos_calls.AFTER, limit=test_videos_calls.LIMIT,
            order=test_videos_calls.ORDER, custom_llm_provider=test_videos_calls.PROVIDER,
            api_base=server.url, api_key=test_videos_calls.GOOD_KEY))
    return extract_original_video_id(VIDEO_PAGE.validate_python(answer)["data"][0]["id"])


def call_skills() -> str:
    with test_skills.SkillsServer() as server:
        listed = asyncio.run(alist_skills(
            custom_llm_provider=test_skills.ANTHROPIC,
            api_base=server.url, api_key=test_skills.GOOD_KEY))
    return listed.data[0].id


def call_evals() -> str:
    with test_evals_calls.EvalsServer() as server:
        listed = asyncio.run(alist_evals(
            limit=5, api_base=server.url, api_key=test_evals_calls.GOOD_KEY))
    return listed.data[0].id


def call_search() -> str:
    with closing(test_search_ocr.SearchOcrServer(test_search_ocr.OK)) as server:
        found = asyncio.run(asearch(
            query="brave search", search_provider=test_search_ocr.SEARCH_PROVIDER,
            max_results=2, api_key=test_search_ocr.GOOD_KEY, api_base=server.url))
    return found.results[0].url


def call_ocr() -> str:
    with closing(test_search_ocr.SearchOcrServer(test_search_ocr.OK)) as server:
        read = asyncio.run(aocr(
            model=test_search_ocr.OCR_MODEL, document=test_search_ocr.OCR_DOCUMENT,
            api_key=test_search_ocr.GOOD_KEY, api_base=server.url))
    return read.pages[0].markdown


def call_rag() -> str | None:
    with test_rag.fake_session():
        answer = asyncio.run(aingest(
            ingest_options=test_rag.ingest_options(), file_id=test_rag.FILE_ID))
    return answer.get("id")


def call_realtime() -> str:
    with closing(test_realtime.RealtimeServer()) as server:
        return asyncio.run(acreate_realtime_client_secret(
            model=test_realtime.MODEL,
            session={"type": "realtime", "instructions": test_realtime.INSTRUCTIONS},
            expires_after={"seconds": test_realtime.SECONDS},
            api_base=server.url, api_key=test_realtime.GOOD_KEY)).value


def call_passthrough() -> tuple[int, bytes]:
    with test_passthrough.PassthroughServer() as server:
        reply = llm_passthrough_route(
            **test_passthrough.call_for(test_passthrough.INPUT_BODY, server.base))
    status, _headers, content = test_passthrough.answer_parts(reply)
    return status, content


def call_decisions() -> str:
    with closing(test_decisions.RecordingServer()) as server:
        response = decisions(
            model=test_decisions.MODEL, input=test_decisions.INPUT_TEXT,
            questions=[test_decisions.PREDICATE_QUESTION], api_key=test_decisions.API_KEY,
            api_base=server.url, custom_llm_provider="openai")
    return DECISION_VIEW.validate_json(response.model_dump_json())["model"]


def call_systemone() -> float:
    with closing(test_decisions.RecordingServer()) as server:
        response = systemone(
            model=test_decisions.SYSTEMONE_MODEL, state=test_decisions.SYSTEMONE_STATE,
            questions=test_decisions.SYSTEMONE_QUESTIONS, api_key=test_decisions.API_KEY,
            api_base=server.url, custom_llm_provider="azure_ai")
    return SYSTEMONE_VIEW.validate_json(response.model_dump_json())["answers"]["greeting"]["noul"]


def call_sandbox() -> str:
    with closing(test_decisions.RecordingServer()) as server:
        handle = asyncio.run(acreate_sandbox(
            provider="e2b", template="python",
            timeout=test_decisions.CREATE_TIMEOUT, allow_internet_access=False,
            api_key=test_decisions.E2B_KEY, api_base=server.url))
    return handle.id


def test_names_cover_every_family() -> None:
    missing = [
        f"{level}: {name}"
        for family in FAMILIES
        for level, reference, ours in level_pairs(family)
        for name in sorted(set(reference) - set(ours))
    ]
    unexpected = [name for name in missing if name not in NOT_PORTED]
    stale = sorted(name for name in NOT_PORTED if name not in missing)
    assert unexpected == []
    assert stale == []
    assert betterlite.file_content_streaming is file_content_streaming


def test_names_async_kind_agrees() -> None:
    disagreements: list[str] = []
    for family in FAMILIES:
        for level, reference, ours in level_pairs(family):
            for name in sorted(set(reference) & set(ours)):
                reference_async = inspect.iscoroutinefunction(reference[name])
                ours_async = inspect.iscoroutinefunction(ours[name])
                if reference_async != ours_async:
                    disagreements.append(f"{level}: {name}")
    assert disagreements == []


def test_names_import_each_family() -> None:
    text = (PACKAGE / "__init__.py").read_text(encoding="utf-8")
    # three families import by name: a second star import of their Final JSON fails pyright
    modules = [
        line.removeprefix("from ").split(" import ")[0]
        for line in text.splitlines()
        if line.startswith("from betterlite")
    ]
    missing = [
        family
        for family in FAMILIES
        if not any(
            module == f"betterlite.{family}" or module.startswith(f"betterlite.{family}.")
            for module in modules
        )
    ]
    assert missing == []
    assert betterlite.aocr is aocr
    assert betterlite.ocr is ocr
    assert betterlite.asearch is asearch
    assert betterlite.search is search
    assert betterlite.allm_passthrough_route is allm_passthrough_route
    assert betterlite.llm_passthrough_route is llm_passthrough_route


def test_calls_share_one_process() -> None:
    assert call_files() == test_file_calls.FILE_ID
    assert call_batches() == batch_server.BATCH_ID
    assert call_fine_tuning() == tuning_server.JOB_ID
    assert call_vector_stores() == vector_server.STORE_ID
    assert call_vector_store_files() == [vector_files_server.FILE_ID]
    assert call_assistants() == assistant_server.ASSISTANT_ID
    assert call_containers() == test_containers_crud.CONTAINER_ID
    assert call_videos() == test_videos_calls.FIRST_ID
    assert call_skills() == test_skills.SKILL_ID
    assert call_evals() == test_evals_calls.EVAL_ID
    assert call_search() == SEARCH_RESULT_URL
    assert call_ocr() == OCR_MARKDOWN
    assert call_rag() == test_rag.COMPLETED_ID
    assert call_realtime() == test_realtime.EPHEMERAL_VALUE
    assert call_passthrough() == (test_passthrough.OK, test_passthrough.ANSWER)
    assert call_decisions() == test_decisions.MODEL
    assert call_systemone() == test_decisions.NOUL
    assert call_sandbox() == test_decisions.SANDBOX_ID


def test_streaming_calls_chunks() -> None:
    with file_server.FileServer() as server:
        made = file_content_streaming(
            file_id=file_server.FILE_ID,
            model="claude-3-haiku",
            custom_llm_provider="openai",
            file_content_request={"extra_headers": {"x-caller": "file-test"}},
            chunk_size=4,
            api_base=server.url,
            api_key=file_server.GOOD_KEY,
        )
        sent = {name.lower(): value for name, value in server.calls[0]["headers"].items()}
        match made:
            case FileContentStreamingResult():
                iterator = made.stream_iterator
                match iterator:
                    case FileContentStreamingResponse():
                        assert iterator.model == "claude-3-haiku"
                        assert iterator.custom_llm_provider == "openai"
                        assert list(iterator) == [
                            file_server.BODY[:4], file_server.BODY[4:8], file_server.BODY[8:],
                        ]
                    case object():
                        raise AssertionError("the stream is not the streaming wrapper")
                assert made.headers[file_server.UPSTREAM_HEADER] == file_server.UPSTREAM_VALUE
            case object():
                raise AssertionError("the streaming entry answered without a stream")
    assert sent["x-caller"] == "file-test"


def test_streaming_calls_buffer() -> None:
    with file_server.FileServer() as server:
        made = file_content_streaming(
            file_id=file_server.FILE_ID,
            custom_llm_provider="azure",
            api_base=server.url,
            api_version="2024-05-01-preview",
            azure_ad_token=file_server.GOOD_KEY,
        )
    match made:
        case HttpxBinaryResponseContent():
            assert made.content == file_server.BODY
        case object():
            raise AssertionError("a provider outside the streaming set answered with a stream")


def test_calls_request_timeout() -> None:
    server = file_server.FileServer(body_delay=0.2)
    with server, pytest.raises(APIConnectionError):
        file_content_streaming(
            file_id=file_server.FILE_ID,
            custom_llm_provider="azure",
            file_content_request={"timeout": 0.05},
            api_base=server.url,
            api_version="2024-05-01-preview",
            azure_ad_token=file_server.GOOD_KEY,
            max_retries=0,
        )


def test_calls_refuse_request_id() -> None:
    with pytest.raises(UnsupportedCallArgument, match="file_id"):
        file_content_streaming(
            file_id=file_server.FILE_ID,
            file_content_request={"file_id": file_server.FILE_ID},
        )


@pytest.mark.parametrize("provider", ["anthropic", "gemini", "bedrock", "manus", "mistral", "xai"])
def test_calls_unbuilt_provider(provider: str) -> None:
    with pytest.raises(NotImplementedError, match="not implemented in this build"):
        file_content_streaming(file_id=file_server.FILE_ID, custom_llm_provider=provider)


def test_client_refused_everywhere() -> None:
    with pytest.raises(UnsupportedCallArgument, match="client"):
        create_file(file=test_file_calls.PAYLOAD, purpose="batch", client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        file_content_streaming(file_id=file_server.FILE_ID, client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        create_batch(
            completion_window=batch_server.WINDOW,
            endpoint=batch_server.ENDPOINT,
            input_file_id=batch_server.INPUT_FILE_ID,
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        create_fine_tuning_job(
            model=test_fine_tuning.MODEL,
            training_file=test_fine_tuning.TRAINING_FILE,
            client="client",
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        vector_store_create(name=vector_server.STORE_NAME, client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        vector_file_create(
            vector_store_id=vector_files_server.STORE_ID,
            file_id=vector_files_server.FILE_ID,
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        get_assistants("openai", client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            acreate_container(name=test_containers_crud.CONTAINER_NAME, client=object())
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(avideo_list(client="client"))
    with pytest.raises(UnsupportedCallArgument, match="client"):
        create_skill(client=object())
    with pytest.raises(UnsupportedCallArgument, match="client"):
        create_eval(
            test_evals_calls.DATA_SOURCE_CONFIG,
            test_evals_calls.TESTING_CRITERIA,
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        search(
            query="brave search",
            search_provider=test_search_ocr.SEARCH_PROVIDER,
            client="client",
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        ocr(
            model=test_search_ocr.OCR_MODEL,
            document=test_search_ocr.OCR_DOCUMENT,
            client="client",
        )
    with test_rag.fake_session(), pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            aquery(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": test_rag.COMPLETED_ID},
                client="client",
            )
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            acreate_realtime_client_secret(model=test_realtime.MODEL, client="client")
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        llm_passthrough_route(
            **test_passthrough.call_for(
                test_passthrough.INPUT_BODY, test_passthrough.DEAD_BASE
            ),
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        decisions(
            model=test_decisions.MODEL, input=test_decisions.INPUT_TEXT, client="http"
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        systemone(
            model=test_decisions.SYSTEMONE_MODEL,
            state=test_decisions.SYSTEMONE_STATE,
            questions=test_decisions.SYSTEMONE_QUESTIONS,
            client="http",
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(acreate_sandbox(provider="e2b", client="client"))
