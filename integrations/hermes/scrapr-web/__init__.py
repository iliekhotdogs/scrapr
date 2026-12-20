"""scrapr as Hermes' web_extract backend. Select it with ``web.extract_backend: scrapr``."""
from __future__ import annotations


def register(ctx) -> None:
    from .provider import ScraprWebProvider
    ctx.register_web_search_provider(ScraprWebProvider())
