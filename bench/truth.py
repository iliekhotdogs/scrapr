"""Check every fact in cases.py against the source, without any tool under test."""
import glob, html, os, re, subprocess, sys, urllib.request
from cases import CASES
from score import facts_missing, norm

CHROME = os.environ.get("CHROME", r"C:\Program Files\Google\Chrome\Application\chrome.exe")

def http(url, enc):
    req = urllib.request.Request(url, headers={"User-Agent": "scrapr-bench/1 (fact check)"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return r.read().decode(enc, "replace")

def chrome(url):
    p = subprocess.run([CHROME, "--headless=new", "--disable-gpu", "--virtual-time-budget=20000", "--dump-dom", url],
                       capture_output=True, timeout=90)
    return p.stdout.decode("utf-8", "replace")

def strip(s):
    s = re.sub(r"(?is)<(script|style)\b.*?</\1>", " ", s)
    s = re.sub(r"(?i)</?(br|p|div|tr|li|h\d|pre)\b[^>]*>", "\n", s)
    return html.unescape(re.sub(r"<[^>]+>", "", s))

bad = 0
for c in CASES:
    if c["truth"] in ("known", "none"):
        print(f"{c['id']:16} {c['truth']}")
        continue
    try:
        raw = (http(c.get("truth_url", c["url"]), c.get("encoding", "utf-8")) if c["truth"] == "http" else chrome(c["url"]))
        text = strip(raw)
        gone = [m for m in c["must"] if norm(m) not in norm(text)]
        gone += [x for r in c.get("rows", []) for x in r if norm(x) not in norm(text)]
        gone += [x for r in c.get("code", []) for x in r if norm(x) not in norm(text)]
        gone += [x for x in c.get("links", []) if x not in raw]
        gone += ["noise:" + n for n in c.get("noise", []) if norm(n) not in norm(text)]
    except Exception as e:
        gone = [f"{type(e).__name__}: {e}"]
    bad += bool(gone)
    print(f"{c['id']:16} {c['truth']:7} {'ok' if not gone else 'MISSING ' + repr(gone)}")
sys.exit(bad > 0)
