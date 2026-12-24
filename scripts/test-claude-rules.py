#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["ast-grep-py==0.51.3", "PyYAML==6.0.3"]
# ///
"""Check which pull request descriptions the form check accepts, and what it says otherwise."""

from pathlib import Path
import re
import runpy
import unittest


pr_errors = runpy.run_path(str(Path(__file__).with_name("check-claude-rules.py")))["pr_errors"]

LINK = "<!-- entire-trail-link-start -->\nhttps://example.com/trails/1\n<!-- entire-trail-link-end -->\n"
REVIEW = "- [x] review budget — local rounds used 1/5: Antigravity"
FIRST_LINE = "first line must be Closes #N or Part of #N"


def body(*rows: str, first: str = "Closes #1\n") -> str:
    return "\n".join([first, "What changed.\n", "## Verification matrix", *rows, ""])


class PrFormTest(unittest.TestCase):
    def errors(self, text: str) -> list[str]:
        return pr_errors(text, 0, "HEAD")

    def test_a_link_block_on_top_or_at_the_end_does_not_matter(self) -> None:
        for name, text in {
            "none": body(REVIEW),
            "top": f"{LINK}\n{body(REVIEW)}",
            "top, CRLF": f"{LINK}\n{body(REVIEW)}".replace("\n", "\r\n"),
            "end": f"{body(REVIEW)}\n{LINK}",
        }.items():
            with self.subTest(name):
                self.assertEqual(self.errors(text), [])

    def test_a_link_block_does_not_replace_the_issue_line(self) -> None:
        for name, text in {
            "top": LINK + body(REVIEW, first="Summary\n"),
            "top, issue later": LINK + body(REVIEW, first="Summary\n\nCloses #1\n"),
            "top, issue line indented": f"{LINK}    {body(REVIEW)}",
            "top, issue on the marker's line": LINK.rstrip() + body(REVIEW),
            "end": body(REVIEW, first="Summary\n") + LINK,
            "only the block": LINK,
            "block never closed": LINK.splitlines()[0] + "\n" + body(REVIEW),
        }.items():
            with self.subTest(name):
                self.assertIn(FIRST_LINE, self.errors(text))

    def test_the_messages_name_forms_that_pass(self) -> None:
        [unchecked] = self.errors(body(REVIEW, "- [ ] visual proof"))
        [review] = self.errors(body("- [x] review budget"))
        examples = re.findall(r'"([^"]+)"', unchecked)
        self.assertEqual(examples, ["N/A - reason", "Pending - reason"])
        for example in examples:
            self.assertEqual(self.errors(body(REVIEW, f"- [ ] visual proof: {example}")), [])
        [example] = re.findall(r'"([^"]+)"', review)
        self.assertEqual(self.errors(body(example)), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
