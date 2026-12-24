VERDICT: PASS

Trivial VT tier. The parser sets a flag when it reads BEL, which the pane's owner takes. No cell, reply or pixel depends on it.

`make vt-neutrality BASE=66e02af51cbcf535ab7dbefaa667a055b1df4c6c SCOPE=bell-423` returned 0/0 on every layer at `8f26214b7c385a07e324ea4cabc4f0726958f01d`: 19 committed corpus cases, the corpus A/B, 15 rich-TUI checks, the colour probe and the fuzz targets. Every daemon it started stopped.
