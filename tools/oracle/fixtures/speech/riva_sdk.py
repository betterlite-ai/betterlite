import base64
import sys
from collections.abc import Iterable
from types import ModuleType, SimpleNamespace
from typing import TypedDict

import httpx
from pydantic import TypeAdapter


class Result(TypedDict):
    transcript: str
    is_final: bool


class Reply(TypedDict):
    results: list[Result]


class Auth:
    def __init__(
        self,
        uri: str,
        *,
        use_ssl: bool,
        metadata_args: list[tuple[str, str]],
    ) -> None:
        self.uri = uri
        self.use_ssl = use_ssl
        self.metadata_args = metadata_args


class Config(dict[str, object]):
    def __init__(self, **values: object) -> None:
        super().__init__(values)
        self.endpointing_config = SimpleNamespace(CopyFrom=self.copy_endpointing)

    def copy_endpointing(self, endpointing: dict[str, object]) -> None:
        self["endpointing_config"] = endpointing


class AudioEncoding:
    LINEAR_PCM = 1
    FLAC = 2
    OGGOPUS = 3


class ASRService:
    def __init__(self, auth: Auth) -> None:
        self.auth = auth

    def streaming_response_generator(
        self,
        audio_chunks: Iterable[bytes],
        streaming_config: Config,
        timeout: float | None = None,
    ) -> list[SimpleNamespace]:
        chunks = [base64.b64encode(chunk).decode() for chunk in audio_chunks]
        response = httpx.post(
            self.auth.uri,
            json={
                "uri": self.auth.uri,
                "use_ssl": self.auth.use_ssl,
                "metadata": self.auth.metadata_args,
                "streaming_config": dict(streaming_config),
                "audio_chunks": chunks,
                "timeout": timeout,
            },
            timeout=timeout,
        )
        response.raise_for_status()
        payload = TypeAdapter(Reply).validate_json(response.content)
        results = [
            SimpleNamespace(
                is_final=item["is_final"],
                alternatives=[SimpleNamespace(transcript=item["transcript"], words=[])],
            )
            for item in payload["results"]
        ]
        return [SimpleNamespace(results=results)]


def proxy_handler_instance(*_args: object, **_kwargs: object) -> None:
    return None


client = ModuleType("riva.client")
for name, value in {
    "Auth": Auth,
    "ASRService": ASRService,
    "AudioEncoding": AudioEncoding,
    "RecognitionConfig": Config,
    "StreamingRecognitionConfig": Config,
    "EndpointingConfig": Config,
}.items():
    setattr(client, name, value)


class RivaModule(ModuleType):
    def __init__(self, client: ModuleType) -> None:
        super().__init__("riva")
        self.client = client


riva = RivaModule(client)
sys.modules["riva"] = riva
sys.modules["riva.client"] = client
