"""Pages scrapr was not developed against.

Written after the first run, and before any code was changed because of it.
They cover the kinds of page scrapr did badly on, plus plain articles that
should not get slower or worse. Run with BENCH_SET=holdout.
"""
CASES = []


def case(cat, id, url, must=(), truth="http", **kw):
    CASES.append({"cat": cat, "id": id, "url": url, "must": list(must), "truth": truth, **kw})


case("javascript", "h-scroll", "https://quotes.toscrape.com/scroll", ["Albert Einstein", "It is our choices, Harry"], truth="chrome")
case("javascript", "h-phones", "https://webscraper.io/test-sites/e-commerce/ajax/phones/touch", ["Nokia 123", "Samsung Galaxy"], truth="chrome")
case("javascript", "h-tablets", "https://webscraper.io/test-sites/e-commerce/scroll/computers/tablets", ["Lenovo IdeaTab"], truth="chrome")
case("javascript", "h-datatable", "https://datatables.net/examples/ajax/simple.html", ["Airi Satou", "Angelica Ramos"], rows=[["Airi Satou", "Accountant", "Tokyo"]], truth="chrome")
case("javascript", "h-angular", "https://demo.realworld.show/", ["Global Feed", "Read more"], truth="chrome")
case("javascript", "h-search-app", "https://hn.algolia.com/?q=rust", ["Why Discord is switching from Go to Rust"], truth="chrome")
case("javascript", "h-swagger", "https://petstore.swagger.io/", ["Everything about your Pets", "/pet/findByStatus"], truth="chrome")
case("javascript", "h-product", "https://web-scraping.dev/product/1", ["Box of Chocolate Candy", "Absolutely delicious!"], truth="chrome")
case("documents", "h-pdf-short", "https://bitcoin.org/bitcoin.pdf", ["Satoshi Nakamoto", "double-spending problem", "Merkle Tree"], truth="known")
case("documents", "h-pdf-columns", "https://arxiv.org/pdf/1512.03385", ["Deep Residual Learning for Image Recognition", "shortcut connections", "COCO object detection dataset"], truth="known")
case("documents", "h-pdf-tiny", "https://www.w3.org/WAI/ER/tests/xhtml/testfiles/resources/pdf/dummy.pdf", ["Dummy PDF file"], truth="known")
W = "https://en.wikipedia.org/wiki/"
case("structure", "h-buildings", W + "List_of_tallest_buildings", ["Burj Khalifa"], rows=[["Burj Khalifa", "828"], ["Shanghai Tower", "632"]])
case("structure", "h-laureates", W + "List_of_Nobel_laureates_in_Physics", ["Albert Einstein"], rows=[["Albert Einstein", "1921"]])
case("languages", "h-shift-jis", "https://www.aozora.gr.jp/cards/000035/files/1567_14913.html", ["走れメロス", "太宰治", "メロスは激怒した"], encoding="shift_jis")
case("articles", "h-rust", W + "Rust_(programming_language)", ["Graydon Hoare", "borrow checker"])
case("articles", "h-joel", "https://www.joelonsoftware.com/2000/08/09/the-joel-test-12-steps-to-better-code/", ["The Joel Test", "Do you make daily builds?"])
case("articles", "h-fowler", "https://martinfowler.com/articles/microservices.html", ["James Lewis", "Smart endpoints and dumb pipes"])
