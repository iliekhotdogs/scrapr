"""Turn results.jsonl into tables:  python report.py OUT_DIR > summary.md

Scores are recomputed from the saved pages, so the rule in score.py is the
only thing that decides them.
"""
import json, sys
from collections import defaultdict
from statistics import mean, median
from cases import CASES
from score import score

out = sys.argv[1]
rows = [json.loads(l) for l in open(out + "/results.jsonl", encoding="utf-8")]
if any(r["kind"] == "parallel2" for r in rows):  # a rerun replaces the first try
    rows = [{**r, "kind": r["kind"].replace("parallel2", "parallel")} for r in rows if r["kind"] != "parallel"]
by_id = {c["id"]: c for c in CASES}
cats = list(dict.fromkeys(c["cat"] for c in CASES))
NAMES = {"scrapr": "scrapr", "scrapr-old": "scrapr before", "firecrawl": "Firecrawl", "jina": "Jina Reader", "tavily-adv": "Tavily advanced", "tavily": "Tavily basic"}
NAMES = {k: v for k, v in NAMES.items() if any(r["kind"] == "read" and r["tool"] == k for r in rows)}
tools = list(NAMES)

reads = [r for r in rows if r["kind"] == "read"]
for r in reads:
    r["text"] = open(f"{out}/pages/{r['case']}.{r['tool']}.{r['round']}.md", encoding="utf-8").read()
    r.update(score(by_id[r["case"]], r))
cell = defaultdict(list)
for r in reads:
    cell[r["tool"], r["case"]].append(r)
acc = {k: mean(x["score"] for x in v) for k, v in cell.items()}

def table(head, body):
    print("| " + " | ".join(head) + " |\n|" + " --- |" * len(head))
    for b in body: print("| " + " | ".join(str(x) for x in b) + " |")
    print()

def pct(x): return f"{100 * x:.0f}%"
def p90(v): v = sorted(v); return v[min(len(v) - 1, int(0.9 * len(v)))]

print("## Accuracy\n")
body = []
for c in cats:
    ids = [x["id"] for x in CASES if x["cat"] == c]
    body.append([f"{c} ({len(ids)})"] + [pct(mean(acc[t, i] for i in ids)) for t in tools])
overall = {t: mean(mean(acc[t, x["id"]] for x in CASES if x["cat"] == c) for c in cats) for t in tools}
body.append(["**average of categories**"] + [f"**{pct(overall[t])}**" for t in tools])
body.append(["average of pages"] + [pct(mean(acc[t, c["id"]] for c in CASES)) for t in tools])
body.append(["pages perfect in every round"] + [f"{sum(acc[t, c['id']] == 1 for c in CASES)} of {len(CASES)}" for t in tools])
body.append(["pages that changed between rounds"] + [sum(len({x['score'] for x in cell[t, c['id']]}) > 1 for c in CASES) for t in tools])
table(["Category (pages)"] + list(NAMES.values()), body)

print("## Speed\n")
shared = [c["id"] for c in CASES if c.get("expect") != "failure" and all(acc[t, c["id"]] == 1 for t in tools)]
def secs(t, ids): return [x["secs"] for i in ids for x in cell[t, i]]
readable = [c["id"] for c in CASES if c.get("expect") != "failure"]
table([f"Seconds"] + list(NAMES.values()), [
    [f"median, the {len(shared)} pages every tool got right"] + [f"{median(secs(t, shared)):.2f}" for t in tools],
    ["slowest tenth starts at, same pages"] + [f"{p90(secs(t, shared)):.2f}" for t in tools],
    [f"median, all {len(readable)} readable pages"] + [f"{median(secs(t, readable)):.2f}" for t in tools],
    ["slowest tenth starts at, all readable"] + [f"{p90(secs(t, readable)):.2f}" for t in tools],
    ["slowest single read"] + [f"{max(secs(t, readable)):.1f}" for t in tools],
    ["median, javascript pages"] + [f"{median(secs(t, [i for i in readable if by_id[i]['cat'] == 'javascript'])):.2f}" for t in tools]])
print("Pages in the shared set: " + ", ".join(shared) + "\n")

print("## Clean output, freshness, load, crawl, cost\n")
body = []
noisy = [c for c in CASES if c.get("noise")]
def noise(t):
    seen = [(len(x["noise"]), len(by_id[x["case"]]["noise"])) for c in noisy for x in cell[t, c["id"]] if "noise" in x]
    return f"{sum(a for a, _ in seen)} of {sum(b for _, b in seen)}" if seen else "-"
body.append(["site furniture left in"] + [noise(t) for t in tools])
fresh = {t: [r["text"] for r in rows if r["kind"] == "fresh" and r["tool"] == t and r["ok"]] for t in tools}
body.append(["different answers from a page that never repeats"] + [f"{len(set(fresh[t]))} of {len(fresh[t])}" if fresh[t] else "no answer" for t in tools])
par = {t: [r for r in rows if r["kind"] == "parallel" and r["tool"] == t] for t in tools}
if all(par.values()):
    body.append(["10 pages at once, median seconds"] + [f"{median(r['secs'] for r in par[t]):.1f}" for t in tools])
    body.append(["10 pages at once, pages right"] + [" / ".join(str(r["good"]) for r in par[t]) for t in tools])
cr = {t: [r for r in rows if r["kind"] == "crawl" and r["tool"] == t] for t in tools}
if any(cr.values()):
    body.append(["10-page crawl, median seconds"] + [f"{median(r['secs'] for r in cr[t]):.1f}" if cr[t] else ("no crawler" if t == "jina" else "not run") for t in tools])
    body.append(["10-page crawl, distinct pages"] + [" / ".join(str(r["distinct"]) for r in cr[t]) or "-" for t in tools])
body.append(["credits used for the reads"] + [f"{sum(r.get('cost') or 0 for r in reads if r['tool'] == t):.0f}" for t in tools])
table(["Measure"] + list(NAMES.values()), body)

cli = [r for r in rows if r["kind"] == "cli"]
if cli:
    print("scrapr as a one-off command: " + ", ".join(f"{w} page {median(r['secs'] for r in cli if r['what'] == w):.1f} s" for w in ("static", "browser")) + " (median).\n")
log = [r for r in rows if r["kind"] == "login"]
if log:
    print("## With the user's own login (scrapr only)\n")
    table(["Page", "Round", "Status", "Viewed as", "Score", "Seconds"], [[r["case"], r["round"], r["status"], r["viewed_as"], pct(r["score"]), r["secs"]] for r in log])

print("## Every page\n")
body = [[c["cat"], f"[{c['id']}]({c['url']})"] + [pct(acc[t, c["id"]]) + f" · {median(x['secs'] for x in cell[t, c['id']]):.1f} s" for t in tools] for c in CASES]
table(["Category", "Page"] + list(NAMES.values()), body)
print("## What was missing\n")
for c in CASES:
    for t in tools:
        miss = [x for r in cell[t, c["id"]] for x in r["missing"]]
        if miss:
            seen = {m: miss.count(m) for m in miss}
            print(f"- {c['id']}, {NAMES[t]}: " + "; ".join(f"{m} (×{n})" for m, n in list(seen.items())[:4]).replace("\n", " "))
