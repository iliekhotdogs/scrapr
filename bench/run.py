"""Run the benchmark:  python run.py OUT_DIR SCRAPR_EXE [REPEATS]

Every tool reads every page REPEATS times. Pages are shuffled in each round
and the tools take turns in random order on each page, one at a time, so slow
minutes on the network or at a site hit everybody alike.

Environment: BENCH_SET=holdout reads the held-out pages, BENCH_OLD=<exe> adds
an earlier scrapr for comparison, BENCH_TOOLS=a,b limits the contenders, and
BENCH_READS_ONLY=1 skips the extra tests.
"""
import json, os, random, statistics, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
from cases import CASES, CRAWL, FRESH, PARALLEL
from score import norm, score
from tools import Firecrawl, Jina, Scrapr, Tavily

out, exe = sys.argv[1], sys.argv[2]
rounds = int(sys.argv[3]) if len(sys.argv) > 3 else 3
os.makedirs(out + "/pages", exist_ok=True)
log = open(out + "/results.jsonl", "a", encoding="utf-8")
random.seed(20261220)

def timed(f, *a):
    t = time.perf_counter()
    try: r = f(*a)
    except Exception as e: r = {"ok": False, "text": "", "error": f"{type(e).__name__}: {e}"[:300], "http_status": None, "final_url": None}
    return r, round(time.perf_counter() - t, 3)

def write(**row):
    log.write(json.dumps(row, ensure_ascii=False) + "\n"); log.flush()

def attempt(tool, url):
    r, secs = timed(tool.read, url)
    if r.get("limited"):            # the vendor's queue, not its scraper: wait and time a clean call
        time.sleep(61); r, secs = timed(tool.read, url)
    return r, secs

visitor = Scrapr(exe, tempfile.mkdtemp(prefix="scrapr-bench-"))   # nobody is logged in here
tools = {"scrapr": visitor, "firecrawl": Firecrawl(), "tavily": Tavily("basic"), "tavily-adv": Tavily("advanced"), "jina": Jina()}
visitor.read("https://example.com/")
if os.environ.get("BENCH_OLD"):
    tools["scrapr-old"] = Scrapr(os.environ["BENCH_OLD"], tempfile.mkdtemp(prefix="scrapr-bench-"))
    tools["scrapr-old"].read("https://example.com/")
if os.environ.get("BENCH_TOOLS"):
    tools = {k: v for k, v in tools.items() if k in os.environ["BENCH_TOOLS"].split(",")}

for rnd in range(1, rounds + 1):
    for case in random.sample(CASES, len(CASES)):
        for name in random.sample(list(tools), len(tools)):
            r, secs = attempt(tools[name], case["url"])
            s = score(case, r)
            with open(f"{out}/pages/{case['id']}.{name}.{rnd}.md", "w", encoding="utf-8") as f:
                f.write(r["text"])
            write(kind="read", round=rnd, tool=name, cat=case["cat"], case=case["id"], secs=secs, chars=len(r["text"]),
                  **s, **{k: v for k, v in r.items() if k != "text"})
            time.sleep(1.2)
    print("round", rnd, "done", flush=True)
if os.environ.get("BENCH_READS_ONLY"):
    for t in tools.values():
        if isinstance(t, Scrapr): t.close()
    sys.exit()

for rnd in range(1, rounds + 1):
    for name in random.sample(list(tools), len(tools)):
        r, secs = attempt(tools[name], FRESH)
        write(kind="fresh", round=rnd, tool=name, secs=secs, text=norm(r["text"])[:200], ok=r["ok"])
        time.sleep(3)
print("freshness done", flush=True)

for rnd in range(1, rounds + 1):
    for name in random.sample(list(tools), len(tools)):
        time.sleep(35 if name == "jina" else 5)
        t = time.perf_counter()
        with ThreadPoolExecutor(10) as pool:
            got = list(pool.map(lambda u: timed(tools[name].read, u)[0], PARALLEL))
        by = {c["url"]: c for c in CASES}
        write(kind="parallel", round=rnd, tool=name, secs=round(time.perf_counter() - t, 3), pages=len(PARALLEL),
              good=sum(score(by[u], r)["score"] == 1 for u, r in zip(PARALLEL, got)), limited=sum(bool(r.get("limited")) for r in got))
print("parallel done", flush=True)

for rnd in range(1, rounds + 1):
    for name in ("scrapr", "firecrawl", "tavily"):
        t = time.perf_counter()
        try: pages, err = tools[name].crawl(CRAWL["url"], CRAWL["limit"], CRAWL["depth"]), None
        except Exception as e: pages, err = [], repr(e)[:300]
        write(kind="crawl", round=rnd, tool=name, secs=round(time.perf_counter() - t, 3), pages=len(pages),
              distinct=len({(u or "").rstrip("/") for u, _ in pages}), filled=sum(len(x) > 100 for _, x in pages), error=err)
        time.sleep(5)
print("crawl done", flush=True)
visitor.close()

# The command line starts a new process, and Chrome when needed, on every call.
for url, what in (("https://www.paulgraham.com/greatwork.html", "static"), ("https://quotes.toscrape.com/js/", "browser")):
    for rnd in range(1, rounds + 1):
        t = time.perf_counter()
        p = subprocess.run([exe, "fetch", "-q", "--no-cache", url], capture_output=True, env={**os.environ, "SCRAPR_HOME": out + "/cli-home"})
        write(kind="cli", round=rnd, tool="scrapr", what=what, secs=round(time.perf_counter() - t, 3), ok=p.returncode == 0)
        time.sleep(1)

# The user's own logins: only scrapr can hold any. Reported apart from the score.
member = Scrapr(exe)
for rnd in range(1, rounds + 1):
    for case in [c for c in CASES if c.get("login")]:
        r, secs = timed(member.read, case["url"])
        write(kind="login", round=rnd, tool="scrapr", case=case["id"], secs=secs, chars=len(r["text"]), **score(case, r),
              **{k: v for k, v in r.items() if k in ("status", "viewed_as", "error")})
        time.sleep(3)
member.close()
print("all done", flush=True)
