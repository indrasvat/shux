# Design review, in place of a `dootsabha` council

No council ran: the coordinating agent had ruled out Codex and `dootsabha` for this
work. The design was settled with the coordinating agent, fault by fault:

- **Blank rows after a grow.** Cap the view at the last line after a resize, and keep the
  held top anchored so that a shrink returns to it. Capping the anchor too would lose it.
- **Hidden trailing spaces.** Strip the prompt's one padding space, not all trailing space.
- **Menu wider than its click area.** Draw menus, help and the welcome toast after the row
  fill is carried into the column of the omitted right border.
- **Borders at 36x6.** A rule that drops the outer border was tried three times and failed
  review each time. It is not in this change; issue #394 records why.
