"""The contenders. Each returns {ok, text, title, http_status, final_url, error}.

Same terms for all: one URL per call, no cache where the tool lets you switch
it off, 60 s at most, the tool's own default cleaning, markdown out.
Keys come from the environment (TAVILY_API_KEY, FIRECRAWL_API_KEY) and are
never printed or saved.
"""
import json, os, re, subprocess, threading, time, urllib.error, urllib.request

LIMIT = 60

def post(url, body=None, headers=None, timeout=LIMIT + 15):
    req = urllib.request.Request(url, data=json.dumps(body).encode() if body is not None else None,
                                 headers={"Content-Type": "application/json", "User-Agent": "scrapr-bench/1", **(headers or {})})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")

def fail(error, **kw):
    return {"ok": False, "text": "", "title": None, "http_status": None, "final_url": None, "error": str(error)[:400], **kw}


class Scrapr:
    """`scrapr mcp`, kept running, the way an agent uses it."""
    def __init__(self, exe, home=None):
        env = dict(os.environ)
        if home:
            env["SCRAPR_HOME"] = os.path.abspath(home)
        self.p = subprocess.Popen([exe, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)
        self.id, self.lock, self.waiting = 0, threading.Lock(), {}
        threading.Thread(target=self._read, daemon=True).start()
        self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}})
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _send(self, m):
        with self.lock:
            self.p.stdin.write((json.dumps(m) + "\n").encode()); self.p.stdin.flush()

    def _read(self):
        for line in self.p.stdout:
            m = json.loads(line)
            slot = self.waiting.pop(m.get("id"), None)
            if slot:
                slot[1] = m; slot[0].set()

    def call(self, method, params, timeout=LIMIT + 75):
        with self.lock:
            self.id += 1; i = self.id
        slot = self.waiting[i] = [threading.Event(), None]
        self._send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
        if not slot[0].wait(timeout):
            raise TimeoutError("no answer from scrapr")
        return slot[1]

    def tool(self, name, **args):
        m = self.call("tools/call", {"name": name, "arguments": args})
        if "error" in m:
            return {"status": "error", "error": m["error"]["message"]}
        return json.loads(m["result"]["content"][0]["text"])

    def read(self, url):
        r = self.tool("fetch", url=url, no_cache=True, max_chars=1_000_000)
        return {"ok": r["status"] == "ok", "text": r.get("markdown") or "", "title": r.get("title"),
                "http_status": r.get("http_status"), "final_url": r.get("final_url"), "error": r.get("error"),
                "status": r["status"], "method": r.get("method"), "viewed_as": r.get("viewed_as"), "cost": 0}

    def crawl(self, url, limit, depth):
        r = self.tool("crawl", url=url, depth=depth, max_pages=limit, max_seconds=120, max_chars_per_page=20000, no_cache=True)
        return [(p.get("final_url"), p.get("markdown") or "") for p in r.get("pages", []) if p["status"] == "ok"]

    def close(self):
        self.p.stdin.close()
        try: self.p.wait(20)
        except subprocess.TimeoutExpired: self.p.kill()


class Tavily:
    def __init__(self, depth):
        self.depth = depth
        self.h = {"Authorization": "Bearer " + os.environ["TAVILY_API_KEY"]}

    def read(self, url):
        code, body = post("https://api.tavily.com/extract", {"urls": [url], "extract_depth": self.depth, "format": "markdown", "timeout": LIMIT}, self.h)
        if code != 200:
            return fail(f"HTTP {code}: {body}")
        d = json.loads(body)
        if not d.get("results"):
            return fail(d.get("failed_results") or "no result")
        r = d["results"][0]
        return {"ok": True, "text": r.get("raw_content") or "", "title": r.get("title"), "http_status": None, "final_url": r.get("url"), "error": None,
                "cost": 0.4 if self.depth == "advanced" else 0.2}

    def crawl(self, url, limit, depth):
        code, body = post("https://api.tavily.com/crawl", {"url": url, "limit": limit, "max_depth": depth, "extract_depth": self.depth, "timeout": 120}, self.h, 180)
        return [(r["url"], r.get("raw_content") or "") for r in json.loads(body).get("results", [])]


class Firecrawl:
    def __init__(self):
        self.h = {"Authorization": "Bearer " + os.environ["FIRECRAWL_API_KEY"]}

    def read(self, url):
        code, body = post("https://api.firecrawl.dev/v2/scrape", {"url": url, "formats": ["markdown"], "maxAge": 0, "timeout": LIMIT * 1000}, self.h)
        if code == 429:
            return fail("rate limited by the vendor", limited=True)
        try: d = json.loads(body)
        except ValueError: return fail(f"HTTP {code}: {body}")
        if not d.get("success"):
            return fail(f"HTTP {code}: {d.get('error')}")
        m = d["data"].get("metadata", {})
        return {"ok": True, "text": d["data"].get("markdown") or "", "title": m.get("title"), "http_status": m.get("statusCode"),
                "final_url": m.get("url"), "error": m.get("error"), "cost": m.get("creditsUsed", 1), "cache": m.get("cacheState")}

    def crawl(self, url, limit, depth):
        code, body = post("https://api.firecrawl.dev/v2/crawl", {"url": url, "limit": limit, "maxDiscoveryDepth": depth,
                          "scrapeOptions": {"formats": ["markdown"], "maxAge": 0}}, self.h)
        job = json.loads(body)
        while True:
            _, body = post("https://api.firecrawl.dev/v2/crawl/" + job["id"], None, self.h)
            d = json.loads(body)
            if d.get("status") in ("completed", "failed", "cancelled"):
                return [(p["metadata"].get("url"), p.get("markdown") or "") for p in d.get("data", [])]
            time.sleep(1)


class Jina:
    """Jina Reader without a key: free, 20 requests a minute."""
    def read(self, url):
        code, body = post("https://r.jina.ai/" + url, None, {"X-No-Cache": "true", "X-Timeout": str(LIMIT), "Accept": "application/json"})
        if code == 429:
            return fail("rate limited by the vendor", limited=True)
        try: d = json.loads(body)
        except ValueError: return fail(f"HTTP {code}: {body}")
        if code != 200 or not d.get("data"):
            return fail(f"HTTP {code}: {d.get('readableMessage') or d.get('message')}")
        r = d["data"]
        told = re.search(r"returned error (\d{3})", r.get("warning") or "")
        return {"ok": True, "text": r.get("content") or "", "title": r.get("title"), "http_status": int(told[1]) if told else None,
                "final_url": r.get("url"), "error": r.get("warning"), "cost": 0}
