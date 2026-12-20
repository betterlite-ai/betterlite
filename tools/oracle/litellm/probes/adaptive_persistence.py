from __future__ import annotations

import asyncio
import importlib.util
import random
import re
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from functools import cache
from pathlib import Path
from random import betavariate as stock_betavariate
from typing import Annotated, ClassVar, Literal

from litellm.router_strategy.adaptive_router.adaptive_router import AdaptiveRouter
from litellm.types.router import AdaptiveRouterConfig, AdaptiveRouterPreferences, RequestType
from pydantic import ConfigDict, Field
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

_FLUSH_INTERVAL = re.compile(r"^_ADAPTIVE_ROUTER_FLUSH_INTERVAL_SECONDS: Final = (\d+)$", re.MULTILINE)


def parse_float(text: str, name: str) -> float:
    try:
        return float(text)
    except ValueError as error:
        raise ProbeError("invalid_request", f"{name} is not a number: {text}") from error


def signal(value: float) -> str:
    return f"{value:.6f}"


@cache
def flush_interval_seconds() -> int:
    spec = importlib.util.find_spec("litellm.proxy.proxy_server")
    if spec is None or spec.origin is None:
        raise ProbeError("invalid_request", "the pinned proxy_server source was not found")
    match = _FLUSH_INTERVAL.search(Path(spec.origin).read_text(encoding="utf-8"))
    if match is None:
        raise ProbeError("invalid_request", "the pinned proxy_server declares no flush interval")
    return int(match.group(1))


class Snapshot(Strict):
    session_id: str
    router_name: str
    model_name: str
    classified_type: str
    misalignment_count: int
    stagnation_count: int
    disengagement_count: int
    satisfaction_count: int
    failure_count: int
    loop_count: int
    exhaustion_count: int
    turn_count: int
    last_processed_turn: int
    clean_credit_awarded: bool
    terminal_status: int | None


class SessionUpdate(Strict):
    classified_type: str
    misalignment_count: int
    stagnation_count: int
    disengagement_count: int
    satisfaction_count: int
    failure_count: int
    loop_count: int
    exhaustion_count: int
    turn_count: int
    last_processed_turn: int
    clean_credit_awarded: bool
    terminal_status: int | None


class RowInput(Strict):
    request_type: str
    model_name: str
    alpha: str
    beta: str


class StartStep(Strict):
    kind: Literal["start"]
    writer: int = 0

    async def apply(self, run: Run) -> str:
        run.start(self.writer)
        return ""


class AddStateStep(Strict):
    kind: Literal["add_state"]
    writer: int = 0
    request_type: str
    model_name: str
    delta_alpha: str
    delta_beta: str

    async def apply(self, run: Run) -> str:
        writer = run.writer(self.writer)
        await writer.router.queue.add_state_delta(
            run.operation.router_name,
            self.request_type,
            self.model_name,
            parse_float(self.delta_alpha, "delta_alpha"),
            parse_float(self.delta_beta, "delta_beta"),
        )
        return ""


class AddStateBulkStep(Strict):
    kind: Literal["add_state_bulk"]
    writer: int = 0
    prefix: str
    count: int
    request_type: str
    delta_alpha: str
    delta_beta: str

    async def apply(self, run: Run) -> str:
        writer = run.writer(self.writer)
        delta_alpha = parse_float(self.delta_alpha, "delta_alpha")
        delta_beta = parse_float(self.delta_beta, "delta_beta")
        for index in range(self.count):
            await writer.router.queue.add_state_delta(
                run.operation.router_name,
                self.request_type,
                f"{self.prefix}{index}",
                delta_alpha,
                delta_beta,
            )
        return ""


class AddSessionStep(Strict):
    kind: Literal["add_session"]
    writer: int = 0
    snapshot: Snapshot

    async def apply(self, run: Run) -> str:
        writer = run.writer(self.writer)
        snapshot = self.snapshot
        # the payload B340's snapshot type hands the queue: counts and bookkeeping, never the transcript
        state_dict: dict[str, object] = {
            "session_id": snapshot.session_id,
            "router_name": snapshot.router_name,
            "model_name": snapshot.model_name,
            "classified_type": snapshot.classified_type,
            "misalignment_count": snapshot.misalignment_count,
            "stagnation_count": snapshot.stagnation_count,
            "disengagement_count": snapshot.disengagement_count,
            "satisfaction_count": snapshot.satisfaction_count,
            "failure_count": snapshot.failure_count,
            "loop_count": snapshot.loop_count,
            "exhaustion_count": snapshot.exhaustion_count,
            "turn_count": snapshot.turn_count,
            "last_processed_turn": snapshot.last_processed_turn,
            "clean_credit_awarded": snapshot.clean_credit_awarded,
            "terminal_status": snapshot.terminal_status,
        }
        await writer.router.queue.add_session_state(
            snapshot.session_id, snapshot.router_name, snapshot.model_name, state_dict
        )
        return ""


class FlushStateStep(Strict):
    kind: Literal["flush_state"]
    writer: int = 0

    async def apply(self, run: Run) -> str:
        _ = await run.writer(self.writer).router.queue.flush_state_to_db(run.prisma)
        return ""


class FlushSessionsStep(Strict):
    kind: Literal["flush_sessions"]
    writer: int = 0

    async def apply(self, run: Run) -> str:
        _ = await run.writer(self.writer).router.queue.flush_session_to_db(run.prisma)
        return ""


class LoadStep(Strict):
    kind: Literal["load"]
    writer: int = 0

    async def apply(self, run: Run) -> str:
        writer = run.writer(self.writer)
        await writer.router.load_state_from_db(run.prisma)
        writer.state_loaded = True
        return ""


class DumpStep(Strict):
    kind: Literal["dump"]
    writer: int = 0

    async def apply(self, _run: Run) -> str:
        return ""


class SelectStep(Strict):
    kind: Literal["select"]
    writer: int = 0
    request_type: str

    async def apply(self, run: Run) -> str:
        writer = run.writer(self.writer)
        try:
            request_type = RequestType(self.request_type)
            with scripted_betavariate(writer.scripted):
                selected = await writer.router.pick_model(request_type=request_type)
        except ValueError as error:
            raise ProbeError("invalid_request", str(error)) from error
        return selected


class AdvanceStep(Strict):
    kind: Literal["advance"]
    writer: int = 0
    millis: int

    async def apply(self, run: Run) -> str:
        await run.advance(self.millis)
        return ""


Step = Annotated[
    StartStep
    | AddStateStep
    | AddStateBulkStep
    | AddSessionStep
    | FlushStateStep
    | FlushSessionsStep
    | LoadStep
    | DumpStep
    | SelectStep
    | AdvanceStep,
    Field(discriminator="kind"),
]


class StateRow(Strict):
    request_type: str
    model_name: str
    alpha: str
    beta: str
    total_samples: int


class Cell(Strict):
    request_type: str
    model: str
    alpha: str
    beta: str
    samples: int
    quality_mean: str


class StepOutput(Strict):
    kind: str
    state_pending: int
    session_pending: int
    max_state_seen: int
    max_session_seen: int
    flushed: int
    db_state_count: int
    db_session_count: int
    state_writes: int
    session_writes: int
    create_fields: list[str]
    update_fields: list[str]
    state_rows: list[StateRow]
    session_rows: list[Snapshot]
    cells: list[Cell]
    selected: str


class Output(Strict):
    flush_interval_seconds: int
    steps: list[StepOutput]


class SnapshotCellRaw(Strict):
    request_type: str
    model: str
    alpha: float
    beta: float
    samples: int
    quality_mean: float


class SnapshotRaw(Strict):
    # LiteLLM's snapshot also carries the feedback and queue counters B340 and B341 own.
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore", strict=True, frozen=True)

    cells: list[SnapshotCellRaw]


class ScriptedRandom(random.Random):
    def __init__(self, samples: list[float]) -> None:
        super().__init__(0)
        self.samples: list[float] = samples
        self.position: int = 0

    @override
    def betavariate(self, alpha: float, beta: float) -> float:
        _ = (alpha, beta)
        if self.position >= len(self.samples):
            raise ProbeError("samples_exhausted", "the request has no scripted bandit sample left")
        value = self.samples[self.position]
        self.position += 1
        return value


@contextmanager
def scripted_betavariate(scripted: ScriptedRandom) -> Generator[None, None, None]:
    random.betavariate = scripted.betavariate
    try:
        yield
    finally:
        random.betavariate = stock_betavariate


class StoreError(Exception):
    pass


class StoredState(Strict):
    alpha: float
    beta: float
    total_samples: int


class RouterWhere(Strict):
    router_name: str


class StateKeyPayload(Strict):
    router_name: str
    request_type: str
    model_name: str


class StateWhere(Strict):
    router_name_request_type_model_name: StateKeyPayload


class SessionKeyPayload(Strict):
    session_id: str
    router_name: str
    model_name: str


class SessionWhere(Strict):
    session_id_router_name_model_name: SessionKeyPayload


class StateCreate(Strict):
    router_name: str
    request_type: str
    model_name: str
    alpha: float
    beta: float
    total_samples: int


class FloatIncrement(Strict):
    increment: float


class IntIncrement(Strict):
    increment: int


class StateUpdate(Strict):
    alpha: FloatIncrement
    beta: FloatIncrement
    total_samples: IntIncrement


class StateRecord(Strict):
    request_type: str
    model_name: str
    alpha: float
    beta: float


class Database:
    def __init__(self) -> None:
        self.states: dict[tuple[str, str, str], StoredState] = {}
        self.sessions: dict[tuple[str, str, str], Snapshot] = {}
        self.fail_state: set[str] = set()
        self.fail_sessions: set[str] = set()
        self.state_writes: int = 0
        self.session_writes: int = 0
        self.create_fields: list[str] = []
        self.update_fields: list[str] = []

    @classmethod
    def build(cls, operation: AdaptivePersistence) -> Database:
        database = cls()
        database.fail_state = set(operation.failing_state_models)
        database.fail_sessions = set(operation.failing_session_ids)
        for row in operation.rows:
            database.states[(operation.router_name, row.request_type, row.model_name)] = StoredState(
                alpha=parse_float(row.alpha, "rows.alpha"),
                beta=parse_float(row.beta, "rows.beta"),
                total_samples=0,
            )
        return database

    def writes(self) -> tuple[int, int]:
        return self.state_writes, self.session_writes


class StateTable:
    def __init__(self, database: Database) -> None:
        self.db: Database = database

    async def find_many(self, *, where: Mapping[str, object]) -> Sequence[StateRecord]:
        router_name = RouterWhere.model_validate(where).router_name
        return [
            StateRecord(request_type=request_type, model_name=model, alpha=state.alpha, beta=state.beta)
            for (router, request_type, model), state in sorted(self.db.states.items(), key=lambda entry: entry[0])
            if router == router_name
        ]

    async def upsert(self, *, where: Mapping[str, object], data: Mapping[str, object]) -> None:
        key = StateWhere.model_validate(where).router_name_request_type_model_name
        create = StateCreate.model_validate(data["create"])
        update = StateUpdate.model_validate(data["update"])
        self.db.state_writes += 1
        if key.model_name in self.db.fail_state:
            raise StoreError(f"the state row {key.model_name} was refused")
        identifier = (key.router_name, key.request_type, key.model_name)
        current = self.db.states.get(identifier)
        if current is None:
            self.db.states[identifier] = StoredState(
                alpha=create.alpha, beta=create.beta, total_samples=create.total_samples
            )
        else:
            self.db.states[identifier] = StoredState(
                alpha=current.alpha + update.alpha.increment,
                beta=current.beta + update.beta.increment,
                total_samples=current.total_samples + update.total_samples.increment,
            )


class SessionTable:
    def __init__(self, database: Database) -> None:
        self.db: Database = database

    async def upsert(self, *, where: Mapping[str, object], data: Mapping[str, object]) -> None:
        key = SessionWhere.model_validate(where).session_id_router_name_model_name
        create = Snapshot.model_validate(data["create"])
        _ = SessionUpdate.model_validate(data["update"])
        self.db.session_writes += 1
        if key.session_id in self.db.fail_sessions:
            raise StoreError(f"the session row {key.session_id} was refused")
        self.db.sessions[(key.session_id, key.router_name, key.model_name)] = create
        self.db.create_fields = sorted(Snapshot.model_fields)
        self.db.update_fields = sorted(SessionUpdate.model_fields)


class DatabaseClient:
    def __init__(self, database: Database) -> None:
        self.litellm_adaptiverouterstate: StateTable = StateTable(database)
        self.litellm_adaptiveroutersession: SessionTable = SessionTable(database)


class Prisma:
    def __init__(self, database: Database) -> None:
        self.db: DatabaseClient = DatabaseClient(database)


class Writer:
    def __init__(self, operation: AdaptivePersistence, samples: list[float]) -> None:
        preferences = {
            model: AdaptiveRouterPreferences(quality_tier=2, strengths=[]) for model in operation.available_models
        }
        self.router: AdaptiveRouter = AdaptiveRouter(
            router_name=operation.router_name,
            config=AdaptiveRouterConfig(available_models=operation.available_models),
            model_to_prefs=preferences,
            model_to_cost={},
        )
        self.scripted: ScriptedRandom = ScriptedRandom(samples)
        self.started: bool = False
        self.state_loaded: bool = False
        self.next_tick: int = 0


class Run:
    def __init__(
        self, operation: AdaptivePersistence, database: Database, prisma: Prisma, writers: list[Writer]
    ) -> None:
        self.operation: AdaptivePersistence = operation
        self.db: Database = database
        self.prisma: Prisma = prisma
        self.writers: list[Writer] = writers
        self.now: int = 0

    def writer(self, index: int) -> Writer:
        if not 0 <= index < len(self.writers):
            raise ProbeError("invalid_request", f"the run has no writer {index}")
        return self.writers[index]

    def start(self, index: int) -> None:
        writer = self.writer(index)
        writer.started = True
        writer.next_tick = self.now + flush_interval_seconds() * 1000

    async def advance(self, millis: int) -> None:
        self.now += millis
        for writer in self.writers:
            if writer.started and self.now >= writer.next_tick:
                await self.tick(writer)
                writer.next_tick = self.now + flush_interval_seconds() * 1000

    async def tick(self, writer: Writer) -> None:
        if not writer.state_loaded:
            await writer.router.load_state_from_db(self.prisma)
            writer.state_loaded = True
        _ = await writer.router.queue.flush_state_to_db(self.prisma)
        _ = await writer.router.queue.flush_session_to_db(self.prisma)

    def state_rows(self) -> list[StateRow]:
        return [
            StateRow(
                request_type=request_type,
                model_name=model,
                alpha=signal(state.alpha),
                beta=signal(state.beta),
                total_samples=state.total_samples,
            )
            for (_router, request_type, model), state in sorted(
                self.db.states.items(), key=lambda entry: entry[0]
            )
        ]

    def session_rows(self) -> list[Snapshot]:
        return [row for _key, row in sorted(self.db.sessions.items(), key=lambda entry: entry[0])]

    async def cells(self, writer: Writer) -> list[Cell]:
        snapshot = SnapshotRaw.model_validate(await writer.router.get_state_snapshot())
        return [
            Cell(
                request_type=cell.request_type,
                model=cell.model,
                alpha=signal(cell.alpha),
                beta=signal(cell.beta),
                samples=cell.samples,
                quality_mean=signal(cell.quality_mean),
            )
            for cell in snapshot.cells
        ]


async def run_step(run: Run, step: Step) -> StepOutput:
    writer = run.writer(step.writer)
    before_state, before_sessions = run.db.writes()
    selected = await step.apply(run)
    queue = await writer.router.queue.queue_size()
    create_fields: list[str] = []
    update_fields: list[str] = []
    if run.db.session_writes > before_sessions:
        create_fields = run.db.create_fields
        update_fields = run.db.update_fields
    state_rows: list[StateRow] = []
    session_rows: list[Snapshot] = []
    cells: list[Cell] = []
    if step.kind == "dump":
        state_rows = run.state_rows()
        session_rows = run.session_rows()
        cells = await run.cells(writer)
    return StepOutput(
        kind=step.kind,
        state_pending=queue["state_pending"],
        session_pending=queue["session_pending"],
        max_state_seen=queue["max_state_seen"],
        max_session_seen=queue["max_session_seen"],
        flushed=(run.db.state_writes + run.db.session_writes) - (before_state + before_sessions),
        db_state_count=len(run.db.states),
        db_session_count=len(run.db.sessions),
        state_writes=run.db.state_writes,
        session_writes=run.db.session_writes,
        create_fields=create_fields,
        update_fields=update_fields,
        state_rows=state_rows,
        session_rows=session_rows,
        cells=cells,
        selected=selected,
    )


async def execute(operation: AdaptivePersistence) -> Output:
    samples = [parse_float(text, "sample") for text in operation.samples]
    database = Database.build(operation)
    prisma = Prisma(database)
    writers = [Writer(operation, samples) for _index in range(max(operation.writers, 1))]
    run = Run(operation, database, prisma, writers)
    steps: list[StepOutput] = [await run_step(run, step) for step in operation.steps]
    return Output(flush_interval_seconds=flush_interval_seconds(), steps=steps)


class AdaptivePersistence(Operation):
    router_name: str
    available_models: list[str]
    samples: list[str] = Field(default_factory=list)
    rows: list[RowInput] = Field(default_factory=list)
    failing_state_models: list[str] = Field(default_factory=list)
    failing_session_ids: list[str] = Field(default_factory=list)
    writers: int = 1
    steps: list[Step]

    @override
    def run(self) -> Output:
        return asyncio.run(execute(self))
