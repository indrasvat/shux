VERDICT: PASS

Trivial tier. The VT-path change counts row swaps and clears under `cfg(test)` and updates the scroll tests. The attach restore worker uses the existing escape sequence order.

`make vt-neutrality BASE=c29472db75f4924d83d871a0676608a3b8829808 SCOPE=s328` compared the corpus, rich TUI recordings, and colour probes at 0/0. Both VT fuzz targets completed their 15-second runs, and the neutrality harness left zero daemons. The report and 54 pixel metrics are alongside this verdict.

The workspace capture follow-up moves pruning and encoding to the blocking pool. The complete binary was included in the new neutrality run.
