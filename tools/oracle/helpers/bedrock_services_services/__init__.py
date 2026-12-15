import json

import litellm
from litellm.types import utils as provider_types
from litellm.types.utils import LlmProviders
from litellm.utils import ProviderConfigManager
from pydantic import JsonValue, TypeAdapter

import bedrock_services_responses as responses
import bedrock_services_s3_listing as listing

from .batches import creation, status
from .files import delete_file, pages, read_file, upload
from .models import (
    JSON,
    MODEL,
    RETRIEVES,
    TEXT,
    Action,
    Image,
    Input,
    Outcomes,
    Reply,
)

litellm.suppress_debug_info = True


def image_call(image: Image) -> JsonValue:
    result = responses.run({"remote_url_inlined": [{
        "input": [{"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": image["url"], "detail": "auto"},
        ]}],
        "data_urls": {} if image["data"] is None else {image["url"]: image["data"]},
    }]})
    mode = "async" if image["batch"] else "sync"
    item = TypeAdapter(Outcomes).validate_python(result)["results"][0][mode]
    if "error" in item:
        return {"error": item["error"]}
    return item.get("body")


def file_call(action: Action, replies: list[Reply]) -> JsonValue:
    kind = action["kind"]
    if kind == "list":
        return pages(replies)
    if kind == "metadata":
        result = listing.run({"operation": "retrieve", "retrieves": [{"file_id": "input"}]})
        row = RETRIEVES.validate_python(result)["results"][0]
        return JSON.validate_json(json.dumps({"unsupported": row.get("failed")}))
    text = TEXT.validate_python(action.get("value"))
    if kind == "upload":
        return upload(text)
    if kind == "content":
        return read_file(text, replies)
    if kind == "delete":
        return delete_file(text, replies)
    raise ValueError("the file action is unknown")


def run(input_value: Input) -> JsonValue:
    action = input_value["action"]
    replies = input_value["replies"]
    kind = action["kind"]
    provider = LlmProviders.BEDROCK
    match kind:
        case "images":
            return image_call(TypeAdapter(Image).validate_python(action.get("value")))
        case "upload" | "metadata" | "content" | "delete" | "list":
            if ProviderConfigManager.get_provider_files_config(MODEL, provider) is None:
                raise ValueError("missing file configuration")
            return file_call(action, replies)
        case "create" | "retrieve" | "status" | "cancel" | "list_batches":
            if ProviderConfigManager.get_provider_batches_config(MODEL, provider) is None:
                raise ValueError("missing batch configuration")
    if kind == "list_batches":
        return {"supported": provider.value in provider_types.LIST_BATCHES_SUPPORTED_PROVIDERS}
    identifier = TEXT.validate_python(action.get("value"))
    if kind == "create":
        return creation(identifier, replies[0])
    return status(kind, identifier, replies)
