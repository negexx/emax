---
name: unfreeze
description: Remove the edit scope set by /freeze.
---

# /unfreeze — Remove the edit scope

Run `node .claude/hooks/edit-scope.mjs clear` and report what it printed. The game-folder block stays on; it is not part of the scope.

Only run this when the user typed `/unfreeze` or asked for it in words — never to get past a denial on your own.
