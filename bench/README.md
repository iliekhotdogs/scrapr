# Benchmark

scrapr against Firecrawl, Tavily (basic and advanced) and Jina Reader.
Results are in `results/`: `before` is the first full run, `after` is the old
and the improved scrapr on the same 48 pages, and `holdout` is every tool on
17 pages chosen before the improvements were written.

    python truth.py                          # check the expected facts at the source
    python run.py out ../target/release/scrapr.exe 3
    python report.py out

Tavily and Firecrawl need `TAVILY_API_KEY` and `FIRECRAWL_API_KEY`. A full run
used about 280 Firecrawl credits.

What to keep in mind when reading it:

- It was written by the people who write scrapr. The pages and the scoring
  were committed before the first run; four facts that were wrong for every
  tool were corrected afterwards (see `cases.py`).
- After the first run scrapr was improved against the 48 pages, so its `after`
  score there flatters it. `holdout` is the fair comparison.
- `holdout` is small (17 pages) and leans towards what scrapr was bad at. It
  has no top sites, so it does not show that many of them refuse scrapr.
- Timing is from one PC in Canada. The services answer over the network;
  scrapr runs on the PC and was already started, as it is for an agent.
- Tavily returned the same "random" page three times: it serves stored copies
  and has no switch for that, so its times are not times to read a page.
- Jina was used without a key, which is slower and more often refused.
- Facts on sites that refuse scripts could not be checked at the source.
