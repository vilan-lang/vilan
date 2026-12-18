# Performance report — v0.59.0

**The most expensive phase is `load+walk`: 30% of the generated app's thread CPU** — the first place to optimize next.

Verdict **green** at `9442da9064`, 2026-12-18, load 1.2. kolt `vilan check`: CPU x1.003, peak RSS x1.000, instructions x1.000 against the previous release (peak RSS judged at x1.05, CPU and instructions at x1.1).

## T2 — instruction counts (instructions:u, class reference)

| subject | count | previous | ratio |
|---|---:|---:|---:|
| example:math | 257,212,018 | — | — |
| example:watch | 318,677,209 | — | — |
| example:browser | 1,415,915,396 | — | — |
| example:fullstack | 2,938,043,417 | — | — |
| example:router | 1,550,733,491 | — | — |
| example:reactive-ui | 1,578,122,652 | — | — |
| example:ssr | 3,367,498,491 | — | — |
| example:canvas | 1,430,158,658 | — | — |
| example:rpc | 1,587,499,378 | — | — |
| example:todo | 4,032,422,707 | — | — |
| example:walkthrough | 4,238,015,918 | — | — |
| genapp:46 | 7,606,158,089 | — | — |
| plain:160 | 2,952,435,145 | — | — |
| plain:320 | 5,905,862,643 | — | — |

## E121 — the editor's targets

| edit | CPU to diagnostics | target | state |
|---|---:|---:|---|
| leaf keystroke (diagnostics_cpu_ms) | 910 ms | 1500 ms | green |
| shared.vl keystroke (diagnostics_cpu_ms) | 160 ms | 500 ms | green |
| model.vl keystroke (diagnostics_cpu_ms) | 360 ms | 600 ms | green |
| model.vl keystroke, importers open (cpu_ms) | 1840 ms | 3000 ms | green |
| css keystroke (diagnostics_cpu_ms) | 990 ms | 1300 ms | green |
| parse break (diagnostics_cpu_ms) | 1760 ms | 2500 ms | green |

Rows measured (8): leaf keystroke, leaf keystroke + pause, shared.vl keystroke, model.vl keystroke, model.vl keystroke, importers open, css keystroke, parse break, parse repair.

> **Series break, leaf keystroke:** Order 56 (N186): target RULED 2026-11-03 by the owner (interim, ~1.1x the quiet estimate; re-taken at the Order 56 seal; the 500 ms mandate stays the arc's goal) - the anchors are unchanged; the exhibit moved from kolt@46c5b59 (the Order 55 seal's pinned copy) to the owner's kolt@2684c70 (2026-11-02, organizations, editor, documents, tasks, desktop: about three times the program), so the figures start a new series.

> **Series break, shared.vl keystroke:** Order 56 (N186): target RULED 2026-11-03 by the owner (interim, ~1.1x the quiet estimate; re-taken at the Order 56 seal; the 500 ms mandate stays the arc's goal) - the anchors are unchanged; the exhibit moved from kolt@46c5b59 (the Order 55 seal's pinned copy) to the owner's kolt@2684c70 (2026-11-02, organizations, editor, documents, tasks, desktop: about three times the program), so the figures start a new series.

> **Series break, model.vl keystroke:** Order 56 (N186): target RULED 2026-11-03 by the owner (interim, ~1.1x the quiet estimate; re-taken at the Order 56 seal; the 500 ms mandate stays the arc's goal) - re-anchored in the same method body, `Channel::create` - the keystroke is at `get_client().get_safe()!.create_channel(org, name)` (the org parameter arrived with organizations, kolt@38a7ac9), hover on `create_channel(org, name)`, and the Find References probe moved from `fun global()` (gone) to `fun ids(talk` (`Channel::ids`, the mirrored store's key-set reader, used in four files none open); the exhibit moved from kolt@46c5b59 (the Order 55 seal's pinned copy) to the owner's kolt@2684c70 (2026-11-02, organizations, editor, documents, tasks, desktop: about three times the program).

> **Series break, model.vl keystroke, importers open:** Order 56 (N186): target RULED 2026-11-03 by the owner (interim, ~1.1x the quiet estimate; re-taken at the Order 56 seal; the 500 ms mandate stays the arc's goal) - the model.vl keystroke's new anchor (`create_channel(org, name)` in `Channel::create`) with client.vl, channel.vl and views.vl open beside it as before; the exhibit moved from kolt@46c5b59 (the Order 55 seal's pinned copy) to the owner's kolt@2684c70 (2026-11-02, organizations, editor, documents, tasks, desktop: about three times the program).

> **Series break, css keystroke:** Order 56 (N186): target RULED 2026-11-03 by the owner (interim, ~1.1x the quiet estimate; re-taken at the Order 56 seal; the 500 ms mandate stays the arc's goal) - the anchors are unchanged; the exhibit moved from kolt@46c5b59 (the Order 55 seal's pinned copy) to the owner's kolt@2684c70 (2026-11-02, organizations, editor, documents, tasks, desktop: about three times the program), so the figures start a new series.

> **Series break, parse break:** Order 56 (N186): target RULED 2026-11-03 by the owner (interim, ~1.1x the quiet estimate; re-taken at the Order 56 seal; the 500 ms mandate stays the arc's goal) - re-anchored from `channel_name.adopt(channel.current_name());` (gone from channel.vl with organizations, kolt@38a7ac9) to `let name = Channel { id }.current_name(g.talk());` in the same channel.vl (the hover card's channel arm) - a statement over the `talk.channels().at(id)` boundary, the `(` opened before it as before; the repair row (`parse repair`) is the undo of the same edit; the exhibit moved from kolt@46c5b59 (the Order 55 seal's pinned copy) to the owner's kolt@2684c70 (2026-11-02, organizations, editor, documents, tasks, desktop: about three times the program).

Growth: plain:160 -> plain:320: x2.000 per doubling (the gate is x2.3).
