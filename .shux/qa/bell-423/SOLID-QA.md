VERDICT: PASS

Trivial VT tier. The parser sets a flag when it reads BEL, which the pane's owner takes. No cell, reply or pixel depends on it.

`make vt-neutrality BASE=58bbb2dfba796e918bbe671e49a6ab27339f343f SCOPE=bell-423` returned 0/0 on every layer at `fdda55991b5ef2023bf606a4d92bff42826ac96f`: 19 committed corpus cases, the corpus A/B, 15 rich-TUI checks, the colour probe and the fuzz targets. Every daemon it started stopped.
