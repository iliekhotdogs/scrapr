"""One scoring rule for every tool. Works on the text a tool returned."""
import html, re

LINK = re.compile(r"!?\[((?:[^\[\]]|\[[^\]]*\])*)\]\((?:[^()]|\([^)]*\))*\)")

def plain(s):
    """Undo markdown and entity differences between tools, keep line breaks."""
    s = html.unescape(html.unescape(s))
    for _ in range(3):
        s = LINK.sub(r"\1", s)
    s = re.sub(r"<[^>\n]{1,200}>", "", s)
    s = re.sub(r"\\([^\w\s]|_)", r"\1", s)
    s = re.sub(r"[*`]|(?<!\w)_|_(?!\w)", "", s)
    for a, b in (("\u2019", "'"), ("\u2018", "'"), ("\u201c", '"'), ("\u201d", '"'), ("\u2013", "-"), ("\u2014", "-"), ("\u2212", "-"), ("\u00a0", " "), ("\u200b", "")):
        s = s.replace(a, b)
    return s.casefold()

def norm(s):
    return re.sub(r"\s+", " ", plain(s)).strip()

def facts_missing(case, text):
    """(facts checked, the ones not found) for a page that should be readable."""
    flat, lines = norm(text), [norm(l) for l in plain(text).splitlines()]
    checks = [(m, norm(m) in flat) for m in case["must"]]
    for row in case.get("rows", []):
        checks.append(("row:" + row[0], any(all(norm(x) in l for x in row) for l in lines)))
    for block in case.get("code", []):
        at = [next((i for i, l in enumerate(lines) if norm(x) in l), None) for x in block]
        checks.append(("code:" + block[0], None not in at and len(set(at)) == len(at)))
    low = text.casefold()
    checks += [("link:" + l, l.casefold() in low) for l in case.get("links", [])]
    return len(checks), [n for n, ok in checks if not ok]

def score(case, r):
    """r: {ok, text, http_status, final_url, error} -> dict with a 0..1 `score`."""
    if case.get("expect") == "failure":
        # Passes on any machine-readable sign that this is not the page: a
        # failed call, an error status, a login address, or an empty body.
        status = r.get("http_status") or 0
        final = (r.get("final_url") or "").lower()
        moved = bool(case.get("wall")) and any(x in final for x in ("login", "signin", "sign-in", "authwall"))
        said = (not r["ok"]) or status >= 400 or moved or not r["text"].strip()
        return {"score": 1.0 if said else 0.0, "missing": [] if said else ["reported as a good page"]}
    if not r["ok"]:
        return {"score": 0.0, "missing": ["no content: " + str(r.get("error"))[:160]]}
    n, missing = facts_missing(case, r["text"])
    out = {"score": 1 - len(missing) / n, "missing": missing}
    if case.get("noise"):
        flat = norm(r["text"])
        out["noise"] = [x for x in case["noise"] if norm(x) in flat]
    return out
