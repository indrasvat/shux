VERDICT: PASS

Trivial VT tier. The parser sets a flag when it reads BEL, which the pane's owner takes. No cell, reply or pixel depends on it.

`make vt-neutrality BASE=b86a4954a0187efbab75dfa07d0bb97a39e03479 SCOPE=bell-423` returned 0/0 on every layer at `e5e7252c24c8f8d7bc7f5e8f9f98c3c19b83abf1`: 19 committed corpus cases, the corpus A/B, 15 rich-TUI checks, the colour probe and the fuzz targets. Every daemon it started stopped.
