---
"fts-patchbay" = "minor"
"patchbay" = "minor"
---

Change journal with undo, dry-run plans and batch writes: every engine-side change is planned (old → new, links added/removed), journaled with its inverse, and revertible with `patchbay undo`; `--dry-run` on preset apply, route and connect changes, and `patchbay apply` for batches (patchbay)
