from typing import Final

# litellm/rag/main.py: the provider whose class runs an ingest pipeline.
INGESTION_REGISTRY: Final[dict[str, str]] = {
    "openai": "openai",
    "bedrock": "bedrock",
    "gemini": "gemini",
    "s3_vectors": "s3_vectors",
    "vertex_ai": "vertex_ai",
}


def get_ingestion_class(provider: str) -> str:
    ingestion_class: Final = INGESTION_REGISTRY.get(provider)
    if ingestion_class is None:
        supported: Final = ", ".join(INGESTION_REGISTRY.keys())
        raise ValueError(
            f"Provider '{provider}' is not supported for RAG ingestion. "
            f"Supported providers: {supported}"
        )
    return ingestion_class


# litellm/rag/utils.py: the three providers whose ingestion needs no transformation class.
RAG_INGESTION_PROVIDERS: Final[dict[str, str]] = {
    "openai": "openai",
    "bedrock": "bedrock",
    "vertex_ai": "vertex_ai",
}
VERTEX_TRANSFORMATION_PROVIDER: Final = "vertex_ai"


def get_rag_ingestion_class(custom_llm_provider: str) -> str:
    ingestion_class: Final = RAG_INGESTION_PROVIDERS.get(custom_llm_provider)
    if ingestion_class is None:
        raise ValueError(
            f"RAG ingestion not supported for provider: {custom_llm_provider}. "
            f"Supported providers: {list(RAG_INGESTION_PROVIDERS.keys())}"
        )
    return ingestion_class


# Vertex needs its own request transformation; OpenAI and Bedrock answer with none.
def get_rag_transformation_class(custom_llm_provider: str) -> str | None:
    if custom_llm_provider == VERTEX_TRANSFORMATION_PROVIDER:
        return VERTEX_TRANSFORMATION_PROVIDER
    return None
