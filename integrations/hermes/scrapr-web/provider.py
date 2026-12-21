"""web_extract through the local scrapr CLI.

Each URL is read with ``scrapr fetch <url>`` (JSON out). scrapr uses its own saved
logins (Reddit), its adapters (Reddit, YouTube, X) and headless Chrome for JS pages.
A URL scrapr does not return ``ok`` for (blocked pages, scanned PDFs, errors) is handed to
Tavily, so nothing that worked before stops working. ``not_found`` and
``login_required`` are reported as they are, without a second request.

scrapr does not search: ``web_search`` stays on ``web.search_backend``.
"""

from __future__ import annotations

import json
import logging
import os
import shutil
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from plugins.web._common import BaseWebSearchProvider, document, page_error, run_extract, search_fail, setup_schema

logger = logging.getLogger(__name__)

# Seconds one scrapr run may take. Hermes gives a whole extract call web.extract_timeout.
_PER_URL_TIMEOUT = int(os.environ.get("SCRAPR_WEB_TIMEOUT", "90"))
_MAX_PARALLEL = 4
# Results scrapr gives that a second backend cannot improve on.
_FINAL = {"not_found", "login_required"}


def _scrapr_exe() -> str:
    explicit = os.environ.get("SCRAPR_EXE")
    if explicit:
        return explicit
    cargo = Path.home() / ".cargo" / "bin" / ("scrapr.exe" if os.name == "nt" else "scrapr")
    if cargo.exists():
        return str(cargo)
    return shutil.which("scrapr") or str(cargo)


def _run_scrapr(url: str) -> dict[str, Any]:
    """One ``scrapr fetch``; returns scrapr's result object, or a synthetic error result."""
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    try:
        proc = subprocess.run(
            [_scrapr_exe(), "fetch", "--quiet", "--", url],
            stdin=subprocess.DEVNULL, capture_output=True, timeout=_PER_URL_TIMEOUT, creationflags=flags,
        )
    except subprocess.TimeoutExpired:
        return {"status": "timeout", "url": url, "error": f"scrapr took longer than {_PER_URL_TIMEOUT}s"}
    except OSError as exc:
        return {"status": "error", "url": url, "error": f"scrapr could not be started: {exc}"}
    try:
        return json.loads(proc.stdout.decode("utf-8", "replace"))
    except ValueError:
        err = proc.stderr.decode("utf-8", "replace").strip().splitlines()
        return {"status": "error", "url": url, "error": (err[-1] if err else f"scrapr exited {proc.returncode}")[:300]}


def _as_document(url: str, r: dict[str, Any]) -> dict[str, Any]:
    title = r.get("title") or ""
    content = r.get("markdown") or r.get("text") or ""
    doc = document(url, title, content, source_url=r.get("final_url") or url)
    doc["metadata"].update({
        "fetched_by": "scrapr",
        "method": r.get("method"),
        "adapter": r.get("adapter"),
        "viewed_as": r.get("viewed_as"),
        "fetched_at": r.get("fetched_at"),
        "warnings": r.get("warnings") or [],
    })
    return doc


def _tavily_fallback(urls: list[str]) -> dict[str, dict[str, Any]]:
    if not urls:
        return {}
    try:
        from plugins.web.tavily.provider import TavilyWebSearchProvider
        docs = TavilyWebSearchProvider().extract(urls)
    except Exception as exc:  # the fallback must never take the call down
        logger.warning("scrapr-web: Tavily fallback failed: %s", exc)
        return {}
    return {d.get("url", ""): d for d in docs or []}


class ScraprWebProvider(BaseWebSearchProvider):
    NAME = "scrapr"
    DISPLAY_NAME = "scrapr (local)"
    KEY_ENV = ""
    EXTRACT = True
    KEYLESS = False

    def is_available(self) -> bool:
        return Path(_scrapr_exe()).exists()

    def supports_search(self) -> bool:
        return False

    def search(self, query: str, limit: int = 5) -> dict[str, Any]:
        return search_fail("scrapr does not search; use web.search_backend for web_search")

    def extract(self, urls: list[str], **kwargs: Any) -> list[dict[str, Any]]:
        def _body() -> list[dict[str, Any]]:
            with ThreadPoolExecutor(max_workers=min(_MAX_PARALLEL, max(1, len(urls)))) as pool:
                results = list(pool.map(_run_scrapr, urls))
            out: dict[str, dict[str, Any]] = {}
            retry: list[str] = []
            for url, r in zip(urls, results):
                status = r.get("status")
                logger.info("scrapr-web: %s -> %s (%s)", url, status, r.get("method"))
                if status == "ok":
                    out[url] = _as_document(url, r)
                elif status in _FINAL:
                    out[url] = page_error(url, f"scrapr: {status}: {r.get('error') or ''}".strip())
                else:
                    retry.append(url)
            fallback = _tavily_fallback(retry)
            for url, r in zip(urls, results):
                if url in out:
                    continue
                doc = fallback.get(url)
                if doc and not doc.get("error") and (doc.get("content") or doc.get("raw_content")):
                    doc.setdefault("metadata", {})["fetched_by"] = "tavily (scrapr: %s)" % r.get("status")
                    out[url] = doc
                else:
                    why = (doc or {}).get("error") or "no content"
                    out[url] = page_error(url, f"scrapr: {r.get('status')}: {r.get('error') or ''}; Tavily: {why}")
            return [out[u] for u in urls]

        return run_extract("scrapr", logger, urls, _body)

    def get_setup_schema(self) -> dict[str, Any]:
        return setup_schema("scrapr", "local · free", "Extract only, through the local scrapr CLI; Tavily fills in.")
