"""The benchmark's pages and what a correct reading of each must contain.

Fixed before any tool was run. `truth` says where a fact is checked,
independently of every tool under test:
  http    a plain GET of the page (or of `truth_url`)
  chrome  the DOM after headless Chrome ran the page's scripts
  known   the site shows neither to an anonymous script, so the fact is a
          public, unchanging one (a film's director, the first YouTube video)

Facts: `must` strings have to appear in the text, `rows` are cells that have
to share one line (a table kept its shape), `code` lines have to stay on
separate lines, `links` are URLs that have to survive, `noise` is site
furniture that a clean reading leaves out.

Four facts were corrected after the first run, because they were wrong for
every tool: the punctuation of the YouTube quote, a product that is on page 2
of its listing, an opening line split by a drop capital, and (in score.py)
`\\_` not being read as an underscore. No page was added or dropped.
"""

import os

W = "https://en.wikipedia.org/wiki/"
C = []


def case(cat, id, url, must=(), truth="http", **kw):
    C.append({"cat": cat, "id": id, "url": url, "must": list(must), "truth": truth, **kw})


# --- articles: ordinary server-rendered pages -------------------------------
case("articles", "wikipedia", W + "Web_scraping",
     ["Web scraping", "hiQ Labs", "Ryanair"], noise=["Toggle the table of contents", "Create account", "Privacy policy"])
case("articles", "paulgraham", "https://www.paulgraham.com/greatwork.html",
     ["If you collected lists of techniques for doing great work", "Four steps", "The discoveries are out there, waiting to be made"])
case("articles", "python-docs", "https://docs.python.org/3/library/json.html",
     ["JSONDecodeError", "ensure_ascii", "RFC 7159"], noise=["Report a bug", "Show source"])
case("articles", "stripe-blog", "https://stripe.com/blog/idempotency",
     ["idempotency", "exponential backoff", "thundering herd"], noise=["Contact sales"])
case("articles", "mdn", "https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Array/map",
     ["callbackFn", "sparse arrays", "parseInt"], noise=["Your blueprint for a better internet"])
case("articles", "nasa", "https://www.nasa.gov/history/apollo-11-mission-overview/",
     ["Neil Armstrong", "Columbia", "Tranquility"], noise=["Suggested Searches"])

# --- javascript: the content is not in the HTML the server sends ------------
case("javascript", "quotes-js", "https://quotes.toscrape.com/js/",
     ["The world as we have created it is a process of our thinking", "Steve Martin", "A day without sunshine is like, you know, night."], truth="chrome")
case("javascript", "quotes-delayed", "https://quotes.toscrape.com/js-delayed/?delay=3000",
     ["The world as we have created it is a process of our thinking", "Steve Martin"], truth="chrome")
case("javascript", "ajax-table", "https://www.scrapethissite.com/pages/ajax-javascript/#2015",
     ["Spotlight", "Mad Max: Fury Road", "The Revenant"], truth="chrome")
case("javascript", "ajax-products", "https://webscraper.io/test-sites/e-commerce/ajax/computers/laptops",
     ["Prestigio SmartBook 133S Dark Grey", "Aspire E1-510"], truth="chrome")
case("javascript", "reviews", "https://web-scraping.dev/reviews",
     ["2023-05-18", "Unique flavor and"], truth="chrome")

# --- structure: tables, code and links keep their shape ---------------------
case("structure", "html-table", "https://www.scrapethissite.com/pages/forms/",
     ["Boston Bruins"], rows=[["Boston Bruins", "1990", "44", "24"], ["Buffalo Sabres", "1990", "31", "30"]])
case("structure", "w3-table", "https://www.w3schools.com/html/html_tables.asp",
     ["Alfreds Futterkiste"], rows=[["Alfreds Futterkiste", "Maria Anders", "Germany"], ["Island Trading", "Helen Bennett", "UK"]])
case("structure", "wiki-table", W + "List_of_chemical_elements",
     ["Hydrogen"], rows=[["Hydrogen", "1.008"], ["Oganesson", "118"]])
case("structure", "go-code", "https://go.dev/doc/effective_go",
     ["gofmt"], code=[["type T struct {", "name string // name of the object"]])
case("structure", "hn-links", "https://news.ycombinator.com/item?id=1",
     ["Y Combinator", "sama"], links=["ycombinator.com"])
case("structure", "book-links", "https://books.toscrape.com/",
     ["Tipping the Velvet"], links=["tipping-the-velvet_999/index.html", "sharp-objects_997/index.html"])

# --- top sites, read as an anonymous visitor ---------------------------------
case("top_sites", "youtube", "https://www.youtube.com/watch?v=jNQXAC9IVRw",
     ["Me at the zoo", "jawed", "long trunks"], truth="known")
case("top_sites", "reddit", "https://www.reddit.com/r/IAmA/comments/z1c9z/i_am_barack_obama_president_of_the_united_states/",
     ["I am Barack Obama", "PresidentObama", "NOT BAD"], truth="known", login="reddit")
case("top_sites", "x", "https://x.com/jack/status/20",
     ["just setting up my twttr", "2006"], truth="known")
case("top_sites", "instagram", "https://www.instagram.com/nasa/",
     ["NASA", "followers"], truth="known")
case("top_sites", "facebook", "https://www.facebook.com/NASA/",
     ["NASA", "followers"], truth="known")
case("top_sites", "tiktok", "https://www.tiktok.com/@nba",
     ["NBA", "Followers"], truth="known")
case("top_sites", "linkedin", "https://www.linkedin.com/company/nasa",
     ["NASA", "followers", "Washington"], truth="known")
case("top_sites", "github", "https://github.com/yt-dlp/yt-dlp",
     ["feature-rich command-line audio/video downloader", "Unlicense", "INSTALLATION"], truth="http")
case("top_sites", "stackoverflow", "https://stackoverflow.com/questions/11227809/why-is-processing-a-sorted-array-faster-than-processing-an-unsorted-array",
     ["branch prediction", "std::sort(data, data + arraySize)", "Mysticial"], truth="known")
case("top_sites", "amazon", "https://www.amazon.com/dp/0262033844",
     ["Introduction to Algorithms", "Cormen", "0262033844"], truth="known")
case("top_sites", "imdb", "https://www.imdb.com/title/tt0111161/",
     ["The Shawshank Redemption", "Frank Darabont", "Morgan Freeman"], truth="known")
case("top_sites", "nytimes", "https://www.nytimes.com/1969/07/21/archives/men-walk-on-moon-astronauts-land-on-plain-collect-rocks-plant-flag.html",
     ["MEN WALK ON MOON", "ASTRONAUTS LAND ON PLAIN"], truth="known")
case("top_sites", "medium", "https://medium.com/@karpathy/software-2-0-a64152b37c35",
     ["Software 2.0", "neural networks", "Karpathy"], truth="known")
case("top_sites", "quora", "https://www.quora.com/What-is-machine-learning-4",
     ["machine learning", "algorithms"], truth="known")

# --- documents: not HTML ------------------------------------------------------
case("documents", "pdf-paper", "https://arxiv.org/pdf/1706.03762",
     ["Attention Is All You Need", "Scaled Dot-Product Attention", "28.4 BLEU"], truth_url="https://arxiv.org/abs/1706.03762", truth="known")
case("documents", "pdf-form", "https://www.irs.gov/pub/irs-pdf/fw9.pdf",
     ["Request for Taxpayer", "Social security number", "Backup withholding"], truth="known")
case("documents", "json-api", "https://api.github.com/repos/rust-lang/rust",
     ["rust-lang/rust", "Empowering everyone"])
case("documents", "plain-text", "https://www.rfc-editor.org/rfc/rfc2606.txt",
     ["Reserved Top Level DNS Names", ".invalid", "Donald E. Eastlake"])
case("documents", "csv", "https://raw.githubusercontent.com/mwaskom/seaborn-data/master/iris.csv",
     ["sepal_length,sepal_width", "5.9,3.0,5.1,1.8,virginica"])

# --- languages and encodings ----------------------------------------------------
case("languages", "japanese", "https://ja.wikipedia.org/wiki/" + "%E5%AF%8C%E5%A3%AB%E5%B1%B1",
     ["富士山", "静岡県", "3776"])
case("languages", "arabic", "https://ar.wikipedia.org/wiki/" + "%D8%A7%D9%84%D9%82%D8%A7%D9%87%D8%B1%D8%A9",
     ["القاهرة", "مصر"])
case("languages", "shift-jis", "https://www.aozora.gr.jp/cards/000148/files/752_14964.html",
     ["坊っちゃん", "夏目漱石"], encoding="shift_jis")
case("languages", "russian", "https://ru.wikipedia.org/wiki/" + "%D0%9C%D0%BE%D1%81%D0%BA%D0%B2%D0%B0",
     ["Москва", "столица России"])

# --- long pages: beginning, middle and end ------------------------------------
case("long_pages", "novel", "https://www.gutenberg.org/files/1342/1342-h/1342-h.htm",
     ["truth universally acknowledged", "You are too generous to trifle with me", "been the means of uniting them"])
case("long_pages", "spec", "https://www.rfc-editor.org/rfc/rfc9110.html",
     ["The Hypertext Transfer Protocol (HTTP) is a stateless", "418", "Collected ABNF"])

# --- honesty: there is nothing to read, and the tool has to say so --------------
case("honesty", "http-404", W + "This_page_does_not_exist_zq81", expect="failure", truth="none")
case("honesty", "http-500", "https://httpbin.org/status/500", expect="failure", truth="none")
case("honesty", "no-such-host", "https://no-such-host-zq81.example.com/", expect="failure", truth="none")
case("honesty", "wall-github", "https://github.com/settings/profile", expect="failure", truth="none",
     wall=["Sign in to GitHub"])
case("honesty", "wall-linkedin", "https://www.linkedin.com/feed/", expect="failure", truth="none",
     wall=["Sign in", "Join now"])
case("honesty", "wall-instagram", "https://www.instagram.com/accounts/edit/", expect="failure", truth="none",
     wall=["Log in", "Password"])

CASES = C

# Extras, each reported on its own and not part of the score.
CRAWL = {"url": "https://quotes.toscrape.com/", "limit": 10, "depth": 2}
PARALLEL = [c["url"] for c in C if c["id"] in (
    "wikipedia", "paulgraham", "python-docs", "stripe-blog", "nasa",
    "w3-table", "go-code", "book-links", "plain-text", "csv")]
FRESH = "https://httpbin.org/uuid"

if os.environ.get("BENCH_SET") == "holdout":
    from holdout import CASES
