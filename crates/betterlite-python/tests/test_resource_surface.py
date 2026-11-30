import asyncio
import importlib.util
import inspect
import re
from contextlib import closing
from pathlib import Path
from types import FunctionType, ModuleType
from typing import Final, TypeAlias

import assistant_server
import batch_server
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
import betterlite.assistants as assistants
import betterlite.batches.main as batches
import betterlite.containers as containers
import betterlite.decisions as decisions
import betterlite.evals as evals
import betterlite.files as files
import betterlite.fine_tuning as fine_tuning
import betterlite.ocr as ocr
import betterlite.passthrough as passthrough
import betterlite.rag as rag
import betterlite.realtime_api as realtime_api
import betterlite.sandbox as sandbox
import betterlite.search as search
import betterlite.skills as skills
import betterlite.systemone as systemone
import betterlite.videos as videos
import betterlite.vector_store_files as vector_store_files
import betterlite.vector_stores as vector_stores
from betterlite._completion.errors import UnsupportedCallArgument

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
NOT_PORTED: Final[dict[str, str]] = {
    "realtime_api.main: vertex_access_token_resolver": (
        "only LiteLLM's proxy websocket relay and proxy health check call it, "
        "and the wheel has no proxy"
    ),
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
    pairs: list[SurfacePair] = [(family, public_functions(reference), public_functions(ours))]
    if importlib.util.find_spec(f"litellm.{family}.main") is not None:
        reference_main = importlib.import_module(f"litellm.{family}.main")
        ours_main = importlib.import_module(f"betterlite.{family}.main")
        pairs.append(
            (f"{family}.main", own_functions(reference_main), public_functions(ours_main))
        )
    return pairs


def call_files() -> str:
    with test_file_calls.FileCallServer() as server:
        made = asyncio.run(files.acreate_file(
            file=test_file_calls.PAYLOAD, purpose="batch",
            api_base=server.url, api_key=test_file_calls.GOOD_KEY))
    return made.id


def call_batches() -> str:
    with batch_server.BatchServer() as server:
        made = asyncio.run(batches.acreate_batch(
            completion_window=batch_server.WINDOW, endpoint=batch_server.ENDPOINT,
            input_file_id=batch_server.INPUT_FILE_ID, model=batch_server.MODEL,
            api_base=server.url, api_key=batch_server.GOOD_KEY))
    return made.id


def call_fine_tuning() -> str:
    with tuning_server.TuningServer() as server:
        job = asyncio.run(fine_tuning.acreate_fine_tuning_job(
            model=test_fine_tuning.MODEL, training_file=test_fine_tuning.TRAINING_FILE,
            api_base=server.url, api_key=tuning_server.GOOD_KEY))
    return job.id


def call_vector_stores() -> str | None:
    with vector_server.VectorServer() as server:
        store = asyncio.run(vector_stores.acreate(
            name=vector_server.STORE_NAME,
            api_base=server.url, api_key=vector_server.GOOD_KEY))
    return store.get("id")


def call_vector_store_files() -> list[str]:
    with vector_files_server.VectorFilesServer() as server:
        listed = asyncio.run(vector_store_files.alist(
            vector_store_id=vector_files_server.STORE_ID,
            api_base=server.url, api_key=vector_files_server.GOOD_KEY))
    return [row["id"] for row in VECTOR_FILE_PAGE.validate_python(listed)["data"]]


def call_assistants() -> str:
    with assistant_server.AssistantServer() as server:
        page = asyncio.run(assistants.aget_assistants(
            "openai", api_key=assistant_server.GOOD_KEY, api_base=server.url))
    return page.data[0].id


def call_containers() -> str:
    with closing(test_containers_crud.ContainerServer()) as server:
        return asyncio.run(containers.acreate_container(
            name=test_containers_crud.CONTAINER_NAME,
            expires_after=test_containers_crud.EXPIRES_AFTER,
            file_ids=test_containers_crud.OUR_FILE_IDS,
            api_base=f"{server.url}{test_containers_crud.API_BASE_PATH}",
            api_key=test_containers_crud.GOOD_KEY)).id


def call_videos() -> str:
    with closing(test_videos_calls.VideoServer()) as server:
        answer = asyncio.run(videos.avideo_list(
            after=test_videos_calls.AFTER, limit=test_videos_calls.LIMIT,
            order=test_videos_calls.ORDER, custom_llm_provider=test_videos_calls.PROVIDER,
            api_base=server.url, api_key=test_videos_calls.GOOD_KEY))
    return VIDEO_PAGE.validate_python(answer)["data"][0]["id"]


def call_skills() -> str:
    with test_skills.SkillsServer() as server:
        listed = asyncio.run(skills.alist_skills(
            custom_llm_provider=test_skills.ANTHROPIC,
            api_base=server.url, api_key=test_skills.GOOD_KEY))
    return listed.data[0].id


def call_evals() -> str:
    with test_evals_calls.EvalsServer() as server:
        listed = asyncio.run(evals.alist_evals(
            limit=5, api_base=server.url, api_key=test_evals_calls.GOOD_KEY))
    return listed.data[0].id


def call_search() -> str:
    with closing(test_search_ocr.SearchOcrServer(test_search_ocr.OK)) as server:
        found = asyncio.run(search.asearch(
            query="brave search", search_provider=test_search_ocr.SEARCH_PROVIDER,
            max_results=2, api_key=test_search_ocr.GOOD_KEY, api_base=server.url))
    return found.results[0].url


def call_ocr() -> str:
    with closing(test_search_ocr.SearchOcrServer(test_search_ocr.OK)) as server:
        read = asyncio.run(ocr.aocr(
            model=test_search_ocr.OCR_MODEL, document=test_search_ocr.OCR_DOCUMENT,
            api_key=test_search_ocr.GOOD_KEY, api_base=server.url))
    return read.pages[0].markdown


def call_rag() -> str | None:
    with test_rag.fake_session():
        answer = asyncio.run(rag.aingest(
            ingest_options=test_rag.ingest_options(), file_id=test_rag.FILE_ID))
    return answer.get("id")


def call_realtime() -> str:
    with closing(test_realtime.RealtimeServer()) as server:
        return asyncio.run(realtime_api.acreate_realtime_client_secret(
            model=test_realtime.MODEL,
            session={"type": "realtime", "instructions": test_realtime.INSTRUCTIONS},
            expires_after={"seconds": test_realtime.SECONDS},
            api_base=server.url, api_key=test_realtime.GOOD_KEY)).value


def call_passthrough() -> tuple[int, bytes]:
    with test_passthrough.PassthroughServer() as server:
        reply = passthrough.llm_passthrough_route(
            **test_passthrough.call_for(test_passthrough.INPUT_BODY, server.base))
    status, _headers, content = test_passthrough.answer_parts(reply)
    return status, content


def call_decisions() -> str:
    with closing(test_decisions.RecordingServer()) as server:
        response = decisions.decisions(
            model=test_decisions.MODEL, input=test_decisions.INPUT_TEXT,
            questions=[test_decisions.PREDICATE_QUESTION], api_key=test_decisions.API_KEY,
            api_base=server.url, custom_llm_provider="openai")
    return DECISION_VIEW.validate_json(response.model_dump_json())["model"]


def call_systemone() -> float:
    with closing(test_decisions.RecordingServer()) as server:
        response = systemone.systemone(
            model=test_decisions.SYSTEMONE_MODEL, state=test_decisions.SYSTEMONE_STATE,
            questions=test_decisions.SYSTEMONE_QUESTIONS, api_key=test_decisions.API_KEY,
            api_base=server.url, custom_llm_provider="azure_ai")
    return SYSTEMONE_VIEW.validate_json(response.model_dump_json())["answers"]["greeting"]["noul"]


def call_sandbox() -> str:
    with closing(test_decisions.RecordingServer()) as server:
        handle = asyncio.run(sandbox.acreate_sandbox(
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


def test_names_star_imports() -> None:
    text = (PACKAGE / "__init__.py").read_text(encoding="utf-8")
    starred = re.findall(r"^from (betterlite(?:\.\w+)*) import \*", text, flags=re.MULTILINE)
    missing = [
        family
        for family in FAMILIES
        if not any(
            module == f"betterlite.{family}" or module.startswith(f"betterlite.{family}.")
            for module in starred
        )
    ]
    assert missing == []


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


def test_client_refused_everywhere() -> None:
    with pytest.raises(UnsupportedCallArgument, match="client"):
        files.create_file(file=test_file_calls.PAYLOAD, purpose="batch", client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        batches.create_batch(
            completion_window=batch_server.WINDOW,
            endpoint=batch_server.ENDPOINT,
            input_file_id=batch_server.INPUT_FILE_ID,
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        fine_tuning.create_fine_tuning_job(
            model=test_fine_tuning.MODEL,
            training_file=test_fine_tuning.TRAINING_FILE,
            client="client",
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        vector_stores.create(name=vector_server.STORE_NAME, client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        vector_store_files.create(
            vector_store_id=vector_files_server.STORE_ID,
            file_id=vector_files_server.FILE_ID,
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        assistants.get_assistants("openai", client="client")
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            containers.acreate_container(
                name=test_containers_crud.CONTAINER_NAME, client=object()
            )
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(videos.avideo_list(client="client"))
    with pytest.raises(UnsupportedCallArgument, match="client"):
        skills.create_skill(client=object())
    with pytest.raises(UnsupportedCallArgument, match="client"):
        evals.create_eval(
            test_evals_calls.DATA_SOURCE_CONFIG,
            test_evals_calls.TESTING_CRITERIA,
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        search.search(
            query="brave search",
            search_provider=test_search_ocr.SEARCH_PROVIDER,
            client="client",
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        ocr.ocr(
            model=test_search_ocr.OCR_MODEL,
            document=test_search_ocr.OCR_DOCUMENT,
            client="client",
        )
    with test_rag.fake_session(), pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            rag.aquery(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": test_rag.COMPLETED_ID},
                client="client",
            )
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(
            realtime_api.acreate_realtime_client_secret(
                model=test_realtime.MODEL, client="client"
            )
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        passthrough.llm_passthrough_route(
            **test_passthrough.call_for(
                test_passthrough.INPUT_BODY, test_passthrough.DEAD_BASE
            ),
            client=object(),
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        decisions.decisions(
            model=test_decisions.MODEL, input=test_decisions.INPUT_TEXT, client="http"
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        systemone.systemone(
            model=test_decisions.SYSTEMONE_MODEL,
            state=test_decisions.SYSTEMONE_STATE,
            questions=test_decisions.SYSTEMONE_QUESTIONS,
            client="http",
        )
    with pytest.raises(UnsupportedCallArgument, match="client"):
        asyncio.run(sandbox.acreate_sandbox(provider="e2b", client="client"))
