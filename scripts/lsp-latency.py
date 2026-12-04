#!/usr/bin/env python3
"""E236: the language server's latency on a real package, under document edits.

Drives a `vilan-lsp` process over stdio (JSON-RPC, the protocol an editor
speaks) through a FIXED edit script on a scratch COPY of a package — kolt by
default, at a pinned commit — and prints one table row per edit:

  - time to diagnostics: the LAST `publishDiagnostics` for the edited file
    before the server goes idle — the analysis's; since E242 the first one is
    the immediate repaint of the followed diagnostics — (wall, debounce
    included: the server waits `clamp(0.3 x last analysis, 150, 500)` ms
    before it starts), the CPU spent up to it, and the CPU the server process
    spent from the edit until it went idle again;
  - the keystroke path: hover, completion, inlay hints and semantic tokens
    asked IMMEDIATELY after the edit, before any analysis has landed — E121's
    <10 ms path (wall: the analysis is running beside them, so their own CPU
    cannot be separated from its);
  - the same four requests once the server is idle (CPU, summed over the
    server's live threads, so a request is measured in nanoseconds, not in
    10 ms clock ticks);
  - peak resident memory (VmHWM) after the edit;
  - user-space INSTRUCTIONS from the edit to idle (E244, perf-b-45's counter):
    a hardware counter attached to every server thread with `inherit`, so the
    analysis threads it spawns later are counted too. Instructions do not move
    with the load average the way CPU time does on this host; `-` where
    `perf_event_open` is refused (`/proc/sys/kernel/perf_event_paranoid`);
  - the analyses an edit ran, counted from the server's `VILAN_PHASE_TIMING`
    lines, where the server prints them; every sample keeps its own phase lines
    (`lsp-context` per analysis, the `hot-set` line), and a sample over 1.5x
    its row's median instructions, or with more analyses than its median, is
    listed under the table with them, so an outlier names its cause (E358).

CPU time, not wall, is the figure to compare: a machine running other work
stretches wall time and leaves CPU time alone (E121's measurement rule — and
record the load average beside every number, which this prints).

A KEYSTROKE-PLUS-PAUSE row (E244) types the leaf keystroke and then RESTS
until the server has been quiet for three seconds: every other row resumes
after 0.4 s of quiet, which is shorter than the dead-code clock's pause, so
the analyses a real pause sets off never show there.

The edits (`SCENARIOS` below): a keystroke in a leaf file, one in the widely
imported `shared.vl`, one in the client model `model.vl` (whose edit
re-analyses the whole client world), one inside a `css { }` block, and an edit that breaks the
parse and then repairs it. Each keystroke is undone after it is measured, so
every repetition starts from the same text. One document is open at a time.

  scripts/lsp-latency.py --kolt ~/code/kolt                    # installed vilan-lsp
  scripts/lsp-latency.py --kolt ~/code/kolt --lsp target/release/vilan-lsp
  scripts/lsp-latency.py --kolt ~/code/kolt --commit 984a1dfb --runs 7
  scripts/lsp-latency.py --kolt ~/code/kolt --callgrind out/ --scenario "parse break"
  scripts/lsp-latency.py --source /path/to/migrated-kolt --lsp target/release/vilan-lsp

`--source DIR` replays the script over a PREPARED tree used as it stands (copied
to the scratch location; no git is run in it) instead of `--kolt` at a commit:
across a breaking release the tip's run takes the migrated kolt while the base's
keeps the release's commit. Every anchor of the chosen scenarios is looked up in
the copy BEFORE the server starts. A scenario whose anchor is missing, or whose
edit anchor occurs more than once (the edit would land on the first, which may
not be the place it means), is SKIPPED by name with the reason in the log
(N174) and the others run; the run refuses only when no scenario is left.
`--json` records the skipped names (`skipped`, with `skipped_reasons`) and which
source the run replayed, so the seal can say a mandate row was not measured and
that the two sides differed.

A MEASUREMENT OF A BROKEN PROGRAM IS NOT A MEASUREMENT (N165): the server stops
early on a program with errors, so every row reads a fraction of its true cost.
Before the first edit the harness runs `vilan check .` in the copy it prepared,
under the compiler it will drive (`--vilan`, default the `vilan` beside
`--lsp`, with the same `VILAN_STD`), and refuses the run, printing the errors,
when that exits non-zero. Order 49's seal read x2..x7 for want of the gitignored
`src/lucide` in the base's archive; this is the check that would have said so.

TWO LAYOUTS (N208). Kolt was reorganised on 2026-11-09: the FLAT layout (every
module in `src/`, `src/shared.vl`, `src/model.vl`, one entry `src/client.vl`)
became the PACKAGES layout (`src/client/...`, `src/server/...`, `src/shared/lib.vl`
imported as `pkg::shared`, library packages under `lib/`, two entries in
`vilan.toml`). `detect_layout` reads which one the copy holds, and each layout has
its own scenario table, session and generated inputs: `SCENARIOS` is the flat
table every seal before N208 measured (unchanged, so a run on that exhibit
measures what it always did), `PACKAGE_SCENARIOS` gives each row the file that
plays the same role in the new tree, under the SAME row names (a row name is a
series in `perf/budgets.toml`; which tree a seal measures is seal.sh's choice).
The JSON records the layout.

`--probes` runs, instead of the latency scenarios, what the owner may feel
beyond the time to diagnostics (M208): the cold open of the client entry; a
BURST of ten keystrokes 80 ms apart (does each cancel the last analysis, and how
long from the LAST keystroke to its diagnostics); the four keystroke-path
requests asked WHILE an analysis is in flight (answered from the landed analysis,
or queued behind it), hover far from the edit among them; and SWITCHING to a
second file of the same world and editing it. After each probe the harness asks
the server for its session summary (`vilan.logSessionSummary`), whose analysis
counts (started / landed / cancelled) and base-cache figures are recorded.

`--callgrind DIR` runs the server under valgrind's callgrind with instrumentation
OFF, switches it on for ONE scenario's measured edit only (`callgrind_control
-i on`), and prints `callgrind_annotate`'s top offenders. Use a binary built
with symbols (`cargo build --profile profiling -p vilan-lsp`); the release
profile strips them.

Standard library only. Linux only (it reads /proc/<pid>/). The server's PID is
recorded at spawn and the harness kills THAT process, never by name.
"""

import argparse
import ctypes
import ctypes.util
import struct
import json
import os
import queue
import shutil
import statistics
import subprocess
import sys
import tarfile
import io
import threading
import time
from pathlib import Path

CLOCK_TICKS = os.sysconf("SC_CLK_TCK")

# The fixed edit script. `edit` is (anchor, offset into it): the edit inserts
# `text` there. `hover` and `completion` are (anchor, offset) too, resolved in
# the CURRENT text of the document each time they are asked, so an edit on the
# same line does not move them — and so they must be found in the EDITED text as
# well as the original one (N150; `anchor_problems` checks both). `references`
# is asked once every edit is undone, against the original text. `repair`
# measures the undo as its own row.
SCENARIOS = [
    {
        "name": "leaf keystroke",
        "file": "src/views.vl",
        "edit": ("\tlet theme_modal = create_theme_modal();", 1),
        "text": " ",
        "hover": ("create_theme_modal();", 3),
        "completion": ("get_prefs().theme.derive", len("get_prefs().")),
    },
    {
        # E244: the same keystroke, then a REAL pause — the dead-code clock's
        # union analyses run, which a row resuming after 0.4 s never sees.
        "name": "leaf keystroke + pause",
        "file": "src/views.vl",
        "edit": ("\tlet theme_modal = create_theme_modal();", 1),
        "text": " ",
        "pause": 3.0,
        "hover": ("create_theme_modal();", 3),
        "completion": ("get_prefs().theme.derive", len("get_prefs().")),
    },
    {
        # M110 S1's acceptance row: the same keystroke with the ENTRY open beside
        # `views.vl`, so the file is served from the client world (M104's world
        # mode) — the row the hot-set world exists for (~14.3 G before it).
        "name": "leaf keystroke, world mode",
        "file": "src/views.vl",
        "also_open": ["src/client.vl"],
        "edit": ("\tlet theme_modal = create_theme_modal();", 1),
        "text": " ",
        "hover": ("create_theme_modal();", 3),
        "completion": ("get_prefs().theme.derive", len("get_prefs().")),
    },
    {
        # N145: anchored on `UserId`'s `Hashable` impl, which kolt@984a1dfb (the
        # v0.44.0 seal's base) and the v0.44.0-migrated tree both hold once. The
        # first anchors (`Transient`'s `ready`/`latest`) left shared.vl with the
        # A150 migration, and the preflight refused the scenario on every tree
        # after it. N150: the completion anchor is the text AFTER the indent —
        # the edit inserts its space inside `\t\t`, and the keystroke-path
        # requests are resolved in the EDITED buffer, so an anchor spanning the
        # insertion point stopped every run mid-scenario.
        "name": "shared.vl keystroke",
        "file": "src/shared.vl",
        "edit": ("\t\tself.uuid.hash()", 2),
        "text": " ",
        "hover": ("self.uuid.hash()", 10),
        "completion": ("self.uuid.hash()", len("self.")),
    },
    {
        # The owner's case: an edit to the client MODEL re-analyses the whole
        # client world — module reuse is all-or-nothing per world (0/82).
        # N186 (Order 56): the same keystroke in `Channel::create`'s body, which
        # took the organization when kolt@38a7ac9 (organizations) arrived:
        # `create_channel(name)` became `create_channel(org, name)` - a NEW
        # series from Order 56 on, on kolt@2684c70. v0.57.0: B711 S2b spells the read
        # `g.talk` (a store handle's field is read with field syntax), so each anchor
        # names both spellings (`settled`); the statement, the boundary and the series
        # are the same.
        "name": "model.vl keystroke",
        "file": "src/model.vl",
        "edit": ("\t\tget_client().get_safe()!.create_channel(org, name)", 2),
        "text": " ",
        "hover": ("create_channel(org, name)", 3),
        "completion": ("get_client().get_safe()!.create_channel", len("get_client().")),
        # M104's hybrid: model.vl open ALONE answers Find References from its
        # entry's world, built on demand after an edit. N186: the probe is
        # `Channel::ids` (the mirrored store's key-set reader), used in
        # `channel.vl`, `documents.vl`, `file_page.vl` and `tasks.vl`, none open;
        # `fun global()` left model.vl with organizations (N174 had moved the
        # probe there from `fun messages(self)` in Order 52).
        "references": ("fun ids(talk", 5),
    },
    {
        # The same edit with the files that import the model OPEN beside it,
        # as the owner's editor has them: an edit re-analyses its open
        # dependents too, and that is the cost the single-document row hides.
        "name": "model.vl keystroke, importers open",
        "file": "src/model.vl",
        "also_open": ["src/client.vl", "src/channel.vl", "src/views.vl"],
        "edit": ("\t\tget_client().get_safe()!.create_channel(org, name)", 2),
        "text": " ",
        "hover": ("create_channel(org, name)", 3),
        "completion": ("get_client().get_safe()!.create_channel", len("get_client().")),
    },
    {
        "name": "css keystroke",
        "file": "src/styles.vl",
        "edit": ("\twidth(size(4));", 1),
        "text": " ",
        "hover": ("min-width(size(4));", 11),
        "completion": ('style::element("placeholder")', len("style::")),
    },
    {
        # N174: a statement over a `g.channels()` boundary in a leaf. The anchors were
        # `let messages = channel.messages();` until the mirrored-store exhibit
        # (A153 S5, kolt@dee494ab) rewrote channel.vl; `channel.current_name()` reads
        # `g.channels().at(self.id).some().name()` (model.vl) - a NEW series from
        # Order 52 on (the shape is the same: a break in a leaf file, then its repair).
        # N186 (Order 56): `channel_name.adopt(..)` left channel.vl with organizations
        # (kolt@38a7ac9); the statement is now the hover card's
        # `let name = Channel { id }.current_name(g.talk());` - `current_name` reads
        # `talk.channels().at(self.id).some().name()` (model.vl), the same boundary
        # shape, and the break opens a `(` before the statement as before. A NEW
        # series from Order 56 on, on kolt@2684c70.
        "name": "parse break",
        "file": "src/channel.vl",
        "edit": (("\t\t\tlet name = Channel { id }.current_name(g.talk());",
                  "\t\t\tlet name = Channel { id }.current_name(g.talk);"), 3),
        "text": "(",
        "repair": "parse repair",
        "hover": (("Channel { id }.current_name(g.talk());", "Channel { id }.current_name(g.talk);"),
                   len("Channel { id }.") + 2),
        "completion": (("Channel { id }.current_name(g.talk());", "Channel { id }.current_name(g.talk);"),
                        len("Channel { id }.")),
    },
]

KEYSTROKE_REQUESTS = ["hover", "completion", "inlay", "tokens"]

# M110 S0's scripted session (`--session`): ten keystrokes in each of four
# places the owner types, with the client ENTRY open beside every file so the
# file is served from the client world (M104's world mode, the case incremental
# analysis is for). Each keystroke is one `didChange`, typed into the text the
# previous keystrokes left — the intermediate states are as broken as typing
# makes them, which is Q10's question — and the four places are undone between
# files so each starts from the tree as it stands. `anchor` is (text, offset
# into it); the keystrokes insert there, in order.
SESSION = [
    {
        "file": "src/views.vl",
        "anchor": ("\tlet theme_modal = create_theme_modal();", len("\tlet theme_modal = create_theme_modal();")),
        "keystrokes": list(" let x=1; "),
    },
    {
        "file": "src/theme.vl",
        "anchor": (
            "\tmut initial_theme = get_prefs().theme.get();",
            len("\tmut initial_theme = get_prefs().theme.get();"),
        ),
        "keystrokes": list(" let y=2; "),
    },
    {
        "file": "src/model.vl",
        "anchor": (
            "\tfun create(org: str, name: str): Result<Result<u53, str>, RpcError> {",
            len("\tfun create(org: str, name: str): Result<Result<u53, str>, RpcError> {"),
        ),
        "keystrokes": list(" let z=3; "),
    },
    {
        "file": "src/styles.vl",
        "anchor": ("\twidth(size(4));", len("\twidth(size(4));")),
        "keystrokes": [" ", "h", "e", "i", "g", "h", "t", "(", "size(4)", ");"],
    },
]
SESSION_COMPANIONS = ["src/client.vl"]

# N208: the same script on the PACKAGES layout (kolt from 2026-11-09 on; first
# taken on kolt@755da23). Every row keeps its name and its role; the files moved
# and one anchor changed:
#   leaf          src/views.vl   -> src/client/app/views.vl (imported only by the
#                                   entry, as before; the anchors are unchanged)
#   world mode    src/client.vl  -> src/client/main.vl (the client entry)
#   shared        src/shared.vl  -> src/shared/lib.vl (`pkg::shared`, imported by
#                                   79 modules of 116, the flat tree's 49 of 126)
#   model         src/model.vl   -> src/client/app/model.vl (imported by 36
#                                   client modules; the anchors are unchanged)
#   importers     + src/client/channels/channel.vl, the entry and views.vl, all
#                   three importers of the model, as before
#   css           src/styles.vl  -> src/client/ui/styles.vl: the same `icon_style`
#                                   `css { }` block, whose lengths are `dp(16)` now
#                                   where they were `size(4)`; the edit keeps its
#                                   place (the block's `width` line) and the hover
#                                   its offset inside the length's call
#   parse break   src/channel.vl -> src/client/channels/channel.vl (unchanged
#                                   anchors)
# A NEW series on this layout: its numbers are not comparable with the flat
# tree's, whose rows `perf/budgets.toml` carries until the owner re-anchors them.
PACKAGE_SCENARIOS = [
    {
        "name": "leaf keystroke",
        "file": "src/client/app/views.vl",
        "edit": ("\tlet theme_modal = create_theme_modal();", 1),
        "text": " ",
        "hover": ("create_theme_modal();", 3),
        "completion": ("get_prefs().theme.derive", len("get_prefs().")),
    },
    {
        "name": "leaf keystroke + pause",
        "file": "src/client/app/views.vl",
        "edit": ("\tlet theme_modal = create_theme_modal();", 1),
        "text": " ",
        "pause": 3.0,
        "hover": ("create_theme_modal();", 3),
        "completion": ("get_prefs().theme.derive", len("get_prefs().")),
    },
    {
        "name": "leaf keystroke, world mode",
        "file": "src/client/app/views.vl",
        "also_open": ["src/client/main.vl"],
        "edit": ("\tlet theme_modal = create_theme_modal();", 1),
        "text": " ",
        "hover": ("create_theme_modal();", 3),
        "completion": ("get_prefs().theme.derive", len("get_prefs().")),
    },
    {
        "name": "shared.vl keystroke",
        "file": "src/shared/lib.vl",
        "edit": ("\t\tself.uuid.hash()", 2),
        "text": " ",
        "hover": ("self.uuid.hash()", 10),
        "completion": ("self.uuid.hash()", len("self.")),
    },
    {
        "name": "model.vl keystroke",
        "file": "src/client/app/model.vl",
        "edit": ("\t\tget_client().get_safe()!.create_channel(org, name)", 2),
        "text": " ",
        "hover": ("create_channel(org, name)", 3),
        "completion": ("get_client().get_safe()!.create_channel", len("get_client().")),
        # `Channel::ids`, used in eight client modules, none open.
        "references": ("fun ids(talk", 5),
    },
    {
        "name": "model.vl keystroke, importers open",
        "file": "src/client/app/model.vl",
        "also_open": ["src/client/main.vl", "src/client/channels/channel.vl", "src/client/app/views.vl"],
        "edit": ("\t\tget_client().get_safe()!.create_channel(org, name)", 2),
        "text": " ",
        "hover": ("create_channel(org, name)", 3),
        "completion": ("get_client().get_safe()!.create_channel", len("get_client().")),
    },
    {
        "name": "css keystroke",
        "file": "src/client/ui/styles.vl",
        "edit": ("\twidth(dp(16));", 1),
        "text": " ",
        "hover": ("min-width(dp(16));", 11),
        "completion": ('style::element("placeholder")', len("style::")),
    },
    {
        "name": "parse break",
        "file": "src/client/channels/channel.vl",
        "edit": (("\t\t\tlet name = Channel { id }.current_name(g.talk());",
                  "\t\t\tlet name = Channel { id }.current_name(g.talk);"), 3),
        "text": "(",
        "repair": "parse repair",
        "hover": (("Channel { id }.current_name(g.talk());", "Channel { id }.current_name(g.talk);"),
                   len("Channel { id }.") + 2),
        "completion": (("Channel { id }.current_name(g.talk());", "Channel { id }.current_name(g.talk);"),
                        len("Channel { id }.")),
    },
]

PACKAGE_SESSION = [
    {
        "file": "src/client/app/views.vl",
        "anchor": ("\tlet theme_modal = create_theme_modal();", len("\tlet theme_modal = create_theme_modal();")),
        "keystrokes": list(" let x=1; "),
    },
    {
        "file": "src/client/ui/theme.vl",
        "anchor": (
            "\tmut initial_theme = get_prefs().theme.get();",
            len("\tmut initial_theme = get_prefs().theme.get();"),
        ),
        "keystrokes": list(" let y=2; "),
    },
    {
        "file": "src/client/app/model.vl",
        "anchor": (
            "\tfun create(org: str, name: str): Result<Result<u53, str>, RpcError> {",
            len("\tfun create(org: str, name: str): Result<Result<u53, str>, RpcError> {"),
        ),
        "keystrokes": list(" let z=3; "),
    },
    {
        "file": "src/client/ui/styles.vl",
        "anchor": ("\twidth(dp(16));", len("\twidth(dp(16));")),
        "keystrokes": [" ", "h", "e", "i", "g", "h", "t", "(", "dp(16)", ");"],
    },
]


def probes(leaf, entry, second):
    """M208's probes (`--probes`) over one layout's files: `leaf` (the leaf row's
    file), `entry` (the client entry), `second` (another module of the same
    world, the parse-break row's file). The anchors are the leaf and parse-break
    rows' own, which both layouts hold; the far hover is a call ~120 lines below
    the edit."""
    edit = ("\tlet theme_modal = create_theme_modal();", len("\tlet theme_modal = create_theme_modal();"))
    near = {"completion": ("get_prefs().theme.derive", len("get_prefs()."))}
    return [
        # The client world opened cold (the first probe, so the server holds no
        # world yet; the std prefix may come from the world cache on disk).
        {"name": "open the client entry", "kind": "open", "file": entry},
        # (a) ten keystrokes 80 ms apart, typed at the end of the leaf row's line
        # (each intermediate text is as broken as typing makes it).
        {"name": "burst of ten keystrokes", "kind": "burst", "file": leaf, "edit": edit,
         "keystrokes": list(" let x=1; "), "interval": 0.08},
        # (b) + (d): the keystroke-path requests asked once the analysis is
        # RUNNING (the server's CPU has risen past the debounce), hover on a call
        # far from the edit.
        {"name": "requests while analysing", "kind": "inflight", "file": leaf,
         "edit": ("\tlet theme_modal = create_theme_modal();", 1), "text": " ",
         "hover": ("provide_app_actions(search_modal", 3), **near},
        # (c) the leaf file edited, then a second module of the same world opened
        # beside it and edited: run 1 is the switch, the rest steady state.
        {"name": "switch to a second file", "kind": "switch",
         "prime": {"file": leaf, "edit": ("\tlet theme_modal = create_theme_modal();", 1), "text": " "},
         "file": second,
         "edit": (("\t\t\tlet name = Channel { id }.current_name(g.talk());",
                  "\t\t\tlet name = Channel { id }.current_name(g.talk);"), 3), "text": " ",
         "hover": (("Channel { id }.current_name(g.talk());", "Channel { id }.current_name(g.talk);"),
                   len("Channel { id }.") + 2),
         "completion": (("Channel { id }.current_name(g.talk());", "Channel { id }.current_name(g.talk);"),
                        len("Channel { id }."))},
    ]


# N208: what each layout carries. `inputs` are the gitignored GENERATED inputs a
# `git archive` lacks and the copy needs to check clean (N165); `perf_gate.py
# prepare_kolt` carries the same list.
LAYOUTS = {
    "flat": {
        "scenarios": SCENARIOS,
        "session": SESSION,
        "companions": SESSION_COMPANIONS,
        "probes": probes("src/views.vl", "src/client.vl", "src/channel.vl"),
    },
    "packages": {
        "scenarios": PACKAGE_SCENARIOS,
        "session": PACKAGE_SESSION,
        "companions": ["src/client/main.vl"],
        "probes": probes("src/client/app/views.vl", "src/client/main.vl", "src/client/channels/channel.vl"),
    },
}

# Every layout's generated inputs, relative to the package root: the flat
# layout's `search-dict`/`src/search-dict` (the const pass reads it) and
# `src/lucide` (the icon module every view imports), and the packages layout's
# `lib/lucide/src/icons` and `lib/search-dict/data` (the same two, as library
# packages). A path a tree does not have is skipped.
UNTRACKED_INPUTS = (
    "search-dict",
    "src/search-dict",
    "lucide",
    "src/lucide",
    "lib/lucide/src/icons",
    "lib/search-dict/data",
)


def detect_layout(root):
    """N208: `packages` for kolt's 2026-11-09 layout (`src/shared/lib.vl` beside
    the client entry `src/client/main.vl`), else `flat` - the layout every
    earlier scenario was written for, and the one a tree that is neither is
    measured as (its anchors then decide what lands)."""
    root = Path(root)
    if (root / "src/shared/lib.vl").is_file() and (root / "src/client/main.vl").is_file():
        return "packages"
    return "flat"


# --- /proc readings -----------------------------------------------------------


def cpu_ms(pid):
    """utime + stime of the whole process, dead threads included (clock ticks,
    so a 10 ms resolution: right for an analysis, too coarse for a request)."""
    with open(f"/proc/{pid}/stat") as handle:
        fields = handle.read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) * 1000.0 / CLOCK_TICKS


def live_threads_ns(pid):
    """CPU nanoseconds summed over the process's LIVE threads (schedstat). Exact,
    but blind to a thread that exits inside the window — so it is read only
    across a request asked while the server is idle."""
    total = 0
    for task in os.listdir(f"/proc/{pid}/task"):
        try:
            with open(f"/proc/{pid}/task/{task}/schedstat") as handle:
                total += int(handle.read().split()[0])
        except (FileNotFoundError, ProcessLookupError, IndexError, ValueError):
            pass
    return total


def memory_kb(pid):
    readings = {}
    with open(f"/proc/{pid}/status") as handle:
        for line in handle:
            if line.startswith(("VmHWM:", "VmRSS:")):
                key, value = line.split(":", 1)
                readings[key] = int(value.split()[0])
    return readings


class InstructionCounter:
    """User-space instructions retired by a process and every thread it spawns
    after attachment (E244): one `perf_event_open` hardware counter per live
    thread, `inherit` set, so an analysis thread spawned later by any of them
    is counted — its count is folded into its parent's when it exits, which is
    why the counter is read at IDLE. `available` is false where the kernel
    refuses the counter; every reading is then `None`."""

    HW_INSTRUCTIONS = 1

    class _Attr(ctypes.Structure):
        _fields_ = [
            ("type", ctypes.c_uint32), ("size", ctypes.c_uint32), ("config", ctypes.c_uint64),
            ("sample_period", ctypes.c_uint64), ("sample_type", ctypes.c_uint64),
            ("read_format", ctypes.c_uint64), ("flags", ctypes.c_uint64),
            ("wakeup_events", ctypes.c_uint32), ("bp_type", ctypes.c_uint32),
            ("config1", ctypes.c_uint64), ("config2", ctypes.c_uint64),
            ("branch_sample_type", ctypes.c_uint64), ("sample_regs_user", ctypes.c_uint64),
            ("sample_stack_user", ctypes.c_uint32), ("clockid", ctypes.c_int32),
            ("sample_regs_intr", ctypes.c_uint64), ("aux_watermark", ctypes.c_uint32),
            ("sample_max_stack", ctypes.c_uint16), ("reserved", ctypes.c_uint16),
        ]

    def __init__(self, pid):
        self.fds = []
        self.available = False
        if not sys.platform.startswith("linux") or os.uname().machine != "x86_64":
            return
        libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
        try:
            for task in os.listdir(f"/proc/{pid}/task"):
                attr = self._Attr()
                attr.type = 0  # PERF_TYPE_HARDWARE
                attr.size = ctypes.sizeof(self._Attr)
                attr.config = self.HW_INSTRUCTIONS
                # inherit (bit 1), exclude_kernel (bit 5), exclude_hv (bit 6).
                attr.flags = (1 << 1) | (1 << 5) | (1 << 6)
                fd = libc.syscall(298, ctypes.byref(attr), int(task), -1, -1, 0)  # perf_event_open
                if fd < 0:
                    raise OSError(ctypes.get_errno(), "perf_event_open")
                self.fds.append(fd)
            self.available = True
        except OSError:
            for fd in self.fds:
                os.close(fd)
            self.fds = []

    def read(self):
        if not self.available:
            return None
        return sum(struct.unpack("q", os.read(fd, 8))[0] for fd in self.fds)


def load_average():
    with open("/proc/loadavg") as handle:
        return " ".join(handle.read().split()[:3])


# --- the protocol ---------------------------------------------------------------


class Server:
    """One `vilan-lsp` process and the reader thread that drains its stdout."""

    def __init__(self, command, cwd, env, stderr_path):
        self.stderr = open(stderr_path, "wb")
        self.log = open(Path(stderr_path).with_suffix(".log"), "w")
        self.process = subprocess.Popen(
            command,
            cwd=cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr,
        )
        self.pid = self.process.pid
        self.next_id = 0
        self.instructions = InstructionCounter(-1)
        self.responses = {}
        self.response_ready = threading.Condition()
        self.publishes = []  # (time, uri, diagnostics)
        self.publish_ready = threading.Condition()
        self.log_messages = []
        self.write_lock = threading.Lock()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _send(self, message):
        body = json.dumps(message).encode()
        with self.write_lock:
            self.process.stdin.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
            self.process.stdin.flush()

    def _read(self):
        stream = self.process.stdout
        while True:
            length = None
            while True:
                line = stream.readline()
                if not line:
                    return
                line = line.strip()
                if not line:
                    break
                if line.lower().startswith(b"content-length:"):
                    length = int(line.split(b":", 1)[1])
            if length is None:
                continue
            message = json.loads(stream.read(length))
            now = time.perf_counter()
            if "id" in message and "method" in message:
                # A server-to-client request (a refresh, a registration): the
                # harness accepts everything and answers null.
                self._send({"jsonrpc": "2.0", "id": message["id"], "result": None})
            elif "id" in message:
                with self.response_ready:
                    self.responses[message["id"]] = (now, message)
                    self.response_ready.notify_all()
            elif message.get("method") == "textDocument/publishDiagnostics":
                params = message["params"]
                # The process's CPU at the moment the publish arrived — what
                # the edit cost up to its diagnostics, without what follows.
                cpu = cpu_ms(self.pid)
                with self.publish_ready:
                    self.publishes.append((now, params["uri"], params["diagnostics"], cpu))
                    self.publish_ready.notify_all()
            elif message.get("method") == "window/logMessage":
                text = message["params"].get("message", "")
                self.log.write(f"{now:.3f} {text}\n")
                self.log.flush()
                self.log_messages.append(text)

    def stderr_mark(self):
        """Where the server's stderr ends now — `stderr_since` reads what
        follows it."""
        self.stderr.flush()
        try:
            return Path(self.stderr.name).stat().st_size
        except OSError:
            return 0

    def stderr_since(self, mark):
        self.stderr.flush()
        try:
            with open(self.stderr.name, "rb") as handle:
                handle.seek(mark)
                return handle.read().decode(errors="replace").splitlines()
        except OSError:
            return []

    def notify(self, method, params):
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def request(self, method, params, timeout=600):
        """Send, wait, and answer (result, wall seconds)."""
        self.next_id += 1
        request_id = self.next_id
        started = time.perf_counter()
        self._send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        with self.response_ready:
            if not self.response_ready.wait_for(lambda: request_id in self.responses, timeout):
                raise TimeoutError(f"{method} timed out after {timeout}s")
            answered, message = self.responses.pop(request_id)
        if "error" in message:
            raise RuntimeError(f"{method}: {message['error']}")
        return message.get("result"), answered - started

    def wait_publish(self, uri, after, timeout=600):
        """The first publish for `uri` strictly after `after`."""
        def found():
            return next(
                (entry for entry in self.publishes if entry[0] > after and entry[1] == uri),
                None,
            )

        with self.publish_ready:
            if not self.publish_ready.wait_for(lambda: found() is not None, timeout):
                raise TimeoutError(f"no diagnostics for {uri} within {timeout}s")
            return found()

    def last_publish(self, uri, after):
        with self.publish_ready:
            entries = [entry for entry in self.publishes if entry[0] > after and entry[1] == uri]
        return entries[-1] if entries else None

    def settle(self, quiet_polls=4, interval=0.1, timeout=600):
        """Wait until the process has spent no CPU for `quiet_polls` polls in a
        row — no analysis, no post-pass, no publish in flight."""
        deadline = time.perf_counter() + timeout
        last = cpu_ms(self.pid)
        quiet = 0
        while quiet < quiet_polls:
            if time.perf_counter() > deadline:
                raise TimeoutError("the server never went idle")
            time.sleep(interval)
            now = cpu_ms(self.pid)
            quiet = quiet + 1 if now == last else 0
            last = now
        return time.perf_counter()

    def stop(self):
        try:
            self.request("shutdown", None, timeout=30)
            self.notify("exit", None)
            self.process.wait(timeout=30)
        except Exception:
            pass
        if self.process.poll() is None:
            # By PID: this process and no other.
            self.process.kill()
            self.process.wait()
        self.stderr.close()
        self.log.close()


# --- text positions ----------------------------------------------------------------


def position(text, offset):
    """An LSP position (UTF-16 columns) for a byte-free str offset."""
    line_start = text.rfind("\n", 0, offset) + 1
    line = text.count("\n", 0, offset)
    character = len(text[line_start:offset].encode("utf-16-le")) // 2
    return {"line": line, "character": character}


def anchor_offset(text, anchor, scenario, what):
    needle, delta = anchor
    at = text.find(needle)
    if at < 0:
        raise SystemExit(
            f"{scenario['name']}: the {what} anchor {needle!r} is not in {scenario['file']} "
            "- the edit script names text at the pinned commit; pass that --commit"
        )
    return at + delta


ANCHOR_KINDS = ("edit", "hover", "completion", "references")


def settled(root, place):
    """An anchor may name its text in more than one SPELLING - a tuple of needles in place of one - where
    a breaking release rewrites the line between the base's source and the tip's migrated copy (v0.57.0:
    B711 S2b turned `g.talk()` into `g.talk`). Each is settled here, once, against the tree being
    replayed: the first spelling the file holds, or the first written when it holds none (the preflight
    then names that one). An anchor's offset counts from its start, so its spellings must agree up to
    the offset. A probe's `prime` place is settled with it. Everything after this sees one needle."""
    place = dict(place)
    try:
        text = (root / place["file"]).read_text()
    except (OSError, KeyError):
        text = ""
    for kind in ANCHOR_KINDS:
        if kind in place and isinstance(place[kind][0], tuple):
            spellings, delta = place[kind]
            place[kind] = (next((spelling for spelling in spellings if spelling in text), spellings[0]), delta)
    if "prime" in place:
        place["prime"] = settled(root, place["prime"])
    return place

# The anchors asked while the scenario's edit is still in the buffer (`measure_edit`'s keystroke-path and
# settled requests), which must therefore survive the edit.
EDITED_ANCHOR_KINDS = ("hover", "completion")


def scenario_problems(root, scenario):
    """One scenario's anchors checked against the tree at `root` before anything runs: a missing
    anchor, an EDIT anchor that occurs more than once (the edit lands on the first occurrence, which may
    not be the place the script means), or a hover/completion anchor the scenario's own edit destroys -
    those are resolved in the EDITED buffer (N150: the `shared.vl` row's completion anchor spanned its
    insertion point, so the preflight passed and every run died mid-scenario). Answers the problems in
    words (empty: every anchor lands)."""
    problems = []
    path = root / scenario["file"]
    try:
        text = path.read_text()
    except OSError as error:
        return [f"{scenario['name']}: cannot read {scenario['file']} ({error.strerror})"]
    for kind in ANCHOR_KINDS:
        if kind not in scenario:
            continue
        needle = scenario[kind][0]
        count = text.count(needle)
        if count == 0:
            problems.append(f"{scenario['name']}: the {kind} anchor {needle!r} is not in {scenario['file']}")
        elif count > 1 and kind == "edit":
            problems.append(f"{scenario['name']}: the edit anchor {needle!r} occurs {count} times in "
                            f"{scenario['file']} - the edit would land on the first")
    edit_needle, edit_delta = scenario["edit"]
    at = text.find(edit_needle)
    if at < 0:
        return problems
    edited = text[: at + edit_delta] + scenario["text"] + text[at + edit_delta :]
    for kind in EDITED_ANCHOR_KINDS:
        if kind not in scenario:
            continue
        needle = scenario[kind][0]
        if needle in text and needle not in edited:
            problems.append(f"{scenario['name']}: the {kind} anchor {needle!r} is not in {scenario['file']} "
                            f"after the scenario's edit - it is asked against the edited text")
    return problems


def anchor_problems(root, scenarios):
    """Every scenario's problems (`scenario_problems`), flat."""
    return [problem for scenario in scenarios for problem in scenario_problems(root, scenario)]


def split_by_anchors(root, scenarios):
    """N174: (the scenarios whose anchors all land, {name: [reasons]} for the others). A scenario that
    does not land is SKIPPED by name, not the whole run refused: the rest are still measurements. The
    skip names the repair row too (`parse break` -> `parse repair`), the seal judges rows by those names."""
    runnable, skipped = [], {}
    for scenario in scenarios:
        problems = scenario_problems(root, scenario)
        if not problems:
            runnable.append(scenario)
            continue
        for name in (scenario["name"], scenario.get("repair")):
            if name:
                skipped[name] = problems
    return runnable, skipped


def end_position(text):
    return position(text, len(text))


# --- the run ----------------------------------------------------------------------------


class Document:
    def __init__(self, server, path):
        self.server = server
        self.uri = path.resolve().as_uri()
        self.text = path.read_text()
        self.version = 1

    def open(self):
        self.server.notify(
            "textDocument/didOpen",
            {"textDocument": {"uri": self.uri, "languageId": "vilan", "version": 1, "text": self.text}},
        )

    def close(self):
        self.server.notify("textDocument/didClose", {"textDocument": {"uri": self.uri}})

    def insert(self, offset, inserted):
        start = position(self.text, offset)
        self.text = self.text[:offset] + inserted + self.text[offset:]
        self._change(start, start, inserted)

    def delete(self, offset, length):
        start = position(self.text, offset)
        end = position(self.text, offset + length)
        self.text = self.text[:offset] + self.text[offset + length :]
        self._change(start, end, "")

    def _change(self, start, end, inserted):
        self.version += 1
        self.server.notify(
            "textDocument/didChange",
            {
                "textDocument": {"uri": self.uri, "version": self.version},
                "contentChanges": [{"range": {"start": start, "end": end}, "text": inserted}],
            },
        )

    def ask(self, kind, scenario):
        """One request of `kind` against the current text; answers wall seconds."""
        identifier = {"textDocument": {"uri": self.uri}}
        if kind == "hover":
            at = anchor_offset(self.text, scenario["hover"], scenario, "hover")
            _, wall = self.server.request("textDocument/hover", {**identifier, "position": position(self.text, at)})
        elif kind == "completion":
            at = anchor_offset(self.text, scenario["completion"], scenario, "completion")
            _, wall = self.server.request(
                "textDocument/completion", {**identifier, "position": position(self.text, at)}
            )
        elif kind == "inlay":
            _, wall = self.server.request(
                "textDocument/inlayHint",
                {**identifier, "range": {"start": {"line": 0, "character": 0}, "end": end_position(self.text)}},
            )
        else:
            _, wall = self.server.request("textDocument/semanticTokens/full", identifier)
        return wall


# E358: the phase lines a sample keeps — one `lsp-context` line per analysis the
# server ran (its legs and costs) and the core's `hot-set` line (what the
# analysis re-walked, and why a prefix or hot world was refused) — so an outlier
# names its cause instead of being one more number in a median.
SAMPLE_PHASES = ("[vilan phase] lsp-context", "[vilan phase] hot-set")


def phase_record(lines):
    """What a sample's stderr window says about the analyses it ran: their
    count (`lsp-context` lines) and the phase lines themselves, in order."""
    kept = [line.strip() for line in lines if line.startswith(SAMPLE_PHASES)]
    return {
        "analyses": sum(1 for line in kept if line.startswith(SAMPLE_PHASES[0])),
        "phase": kept,
    }


def outliers(rows, ratio=1.5):
    """E358: every sample whose instructions exceed `ratio` x its row's median, or
    that ran more analyses than the row's median — `(row, run, sample)`, the
    run counted from 1."""
    found = []
    for name, samples in rows.items():
        instructions = median([sample.get("instructions") for sample in samples])
        analyses = median([sample.get("analyses") for sample in samples])
        for run, sample in enumerate(samples, start=1):
            heavy = (
                sample.get("instructions") is not None
                and instructions == instructions
                and sample["instructions"] > ratio * instructions
            )
            extra = (
                sample.get("analyses") is not None
                and analyses == analyses
                and sample["analyses"] > analyses
            )
            if heavy or extra:
                found.append((name, run, sample))
    return found


def print_outliers(rows):
    found = outliers(rows)
    if not found:
        return
    print()
    print("Outliers (E358): instructions over 1.5x the row's median, or more analyses than its median.")
    for name, run, sample in found:
        instructions = sample.get("instructions")
        shown = "-" if instructions is None else f"{instructions / 1e9:.2f} G"
        print(f"- {name}, run {run}: {shown}, {sample.get('analyses')} analyses")
        for line in sample.get("phase", []):
            print(f"    {line}")


def measure_edit(server, document, scenario, apply):
    """Apply one edit and measure it: the keystroke-path requests first, then
    diagnostics, then idle, then the settled requests."""
    cpu_before = cpu_ms(server.pid)
    instructions_before = server.instructions.read()
    mark = server.stderr_mark()
    started = time.perf_counter()
    apply()
    keystroke = {kind: document.ask(kind, scenario) * 1000 for kind in KEYSTROKE_REQUESTS}
    first = server.wait_publish(document.uri, started)
    # E244: a PAUSE row rests until the server has been quiet that long, so
    # whatever a real pause sets off (the dead-code clock's analyses) runs and
    # is counted; every other row resumes after 0.4 s of quiet.
    settled_at = server.settle(quiet_polls=int(scenario.get("pause", 0.4) * 10))
    last = server.last_publish(document.uri, started)
    cpu_after = cpu_ms(server.pid)
    instructions_after = server.instructions.read()
    record = phase_record(server.stderr_since(mark))
    settled = {}
    for kind in KEYSTROKE_REQUESTS:
        before = live_threads_ns(server.pid)
        wall = document.ask(kind, scenario)
        settled[kind] = ((live_threads_ns(server.pid) - before) / 1e6, wall * 1000)
    errors = sum(1 for diagnostic in last[2] if diagnostic.get("severity", 1) == 1) if last else 0
    # Every publish the edit caused, to any file — the open dependents'
    # re-analyses among them.
    with server.publish_ready:
        caused = [entry for entry in server.publishes if started < entry[0] <= settled_at]
    everything = max(caused, key=lambda entry: entry[0]) if caused else None
    # The ANALYSIS's publish is the last one before idle: since E242 the
    # server republishes the followed diagnostics at once, before any
    # analysis, and that repaint is the first publish an edit gets.
    landed = last or first
    return {
        "diagnostics_ms": (landed[0] - started) * 1000,
        "diagnostics_cpu_ms": landed[3] - cpu_before,
        "first_publish_ms": (first[0] - started) * 1000,
        "instructions": (
            instructions_after - instructions_before
            if instructions_before is not None and instructions_after is not None
            else None
        ),
        # None where the server prints no phase lines (VILAN_PHASE_TIMING unset
        # by the caller's environment, or a server that predates the line).
        "analyses": record["analyses"] if record["phase"] else None,
        "phase": record["phase"],
        "all_published_ms": (everything[0] - started) * 1000 if everything else None,
        "all_published_cpu_ms": everything[3] - cpu_before if everything else None,
        "files_republished": len({entry[1] for entry in caused}),
        "cpu_ms": cpu_after - cpu_before,
        "settle_ms": (settled_at - started) * 1000,
        "errors": errors,
        "keystroke": keystroke,
        "settled": settled,
        "memory": memory_kb(server.pid),
    }


def measure_references(server, document, scenario):
    """One Find References at the scenario's anchor, at rest: CPU of the whole
    process (the request may build the entry's world), instructions, wall, and
    how many locations in how many files it answered."""
    at = anchor_offset(document.text, scenario["references"], scenario, "references")
    # Rest past the dead-code clock's idle window (600 ms) first, so its
    # entry analyses are not counted against the request.
    server.settle(quiet_polls=15)
    cpu_before = cpu_ms(server.pid)
    instructions_before = server.instructions.read()
    result, wall = server.request(
        "textDocument/references",
        {
            "textDocument": {"uri": document.uri},
            "position": position(document.text, at),
            "context": {"includeDeclaration": True},
        },
    )
    server.settle()
    instructions_after = server.instructions.read()
    locations = result or []
    return {
        "cpu_ms": cpu_ms(server.pid) - cpu_before,
        "wall_ms": wall * 1000,
        "instructions": (
            instructions_after - instructions_before
            if instructions_before is not None and instructions_after is not None
            else None
        ),
        "locations": len(locations),
        "files": len({location["uri"] for location in locations}),
    }


def run_scenario(server, root, scenario, runs, callgrind=False):
    companions = [Document(server, root / relative) for relative in scenario.get("also_open", [])]
    for companion in companions:
        opened = time.perf_counter()
        companion.open()
        server.wait_publish(companion.uri, opened)
        server.settle()
    document = Document(server, root / scenario["file"])
    opened = time.perf_counter()
    cpu_before = cpu_ms(server.pid)
    document.open()
    first = server.wait_publish(document.uri, opened)
    server.settle()
    cold = {
        "diagnostics_ms": (first[0] - opened) * 1000,
        "diagnostics_cpu_ms": first[3] - cpu_before,
        "cpu_ms": cpu_ms(server.pid) - cpu_before,
        "memory": memory_kb(server.pid),
    }
    rows = {scenario["name"]: []}
    if scenario.get("repair"):
        rows[scenario["repair"]] = []
    for _ in range(runs):
        at = anchor_offset(document.text, scenario["edit"], scenario, "edit")
        if callgrind:
            subprocess.run(["callgrind_control", "-i", "on", str(server.pid)], check=True, capture_output=True)
        rows[scenario["name"]].append(
            measure_edit(server, document, scenario, lambda: document.insert(at, scenario["text"]))
        )
        if callgrind:
            subprocess.run(["callgrind_control", "-i", "off", str(server.pid)], check=True, capture_output=True)
        undo = lambda: document.delete(at, len(scenario["text"]))
        if scenario.get("repair"):
            rows[scenario["repair"]].append(measure_edit(server, document, scenario, undo))
        else:
            undone = time.perf_counter()
            undo()
            server.wait_publish(document.uri, undone)
            server.settle()
    if scenario.get("references"):
        cold["references"] = [measure_references(server, document, scenario) for _ in range(2)]
    document.close()
    for samples in rows.values():
        for sample in samples:
            sample["companions"] = len(companions)
    for companion in companions:
        companion.close()
    server.settle()
    return cold, rows


def phase_fields(line, prefix):
    """`name value` pairs after `prefix`, as a dict of strings."""
    words = line[len(prefix):].split()
    return {words[index]: words[index + 1] for index in range(0, len(words) - 1, 2)}


def counter_fields(line, prefix):
    """`name=value` fields after `prefix`, as a dict of strings."""
    return dict(word.split("=", 1) for word in line[len(prefix):].split() if "=" in word)


def run_session(server, root, session, companion_files):
    """M110 S0: the scripted session — per keystroke, what the analysis re-walked
    and what moved (the server's `hot-set` phase line and `incremental` counters
    line), its instructions and analyses, and Q10's broken-signature count."""
    companions = [Document(server, root / relative) for relative in companion_files]
    for companion in companions:
        opened = time.perf_counter()
        companion.open()
        server.wait_publish(companion.uri, opened)
        server.settle()
    rows = []
    for place in session:
        document = Document(server, root / place["file"])
        opened = time.perf_counter()
        document.open()
        server.wait_publish(document.uri, opened)
        server.settle()
        offset = anchor_offset(document.text, place["anchor"], {"name": "session", "file": place["file"]}, "anchor")
        typed = ""
        for number, keystroke in enumerate(place["keystrokes"], start=1):
            mark = server.stderr_mark()
            instructions_before = server.instructions.read()
            cpu_before = cpu_ms(server.pid)
            started = time.perf_counter()
            document.insert(offset, keystroke)
            offset += len(keystroke)
            typed += keystroke
            server.wait_publish(document.uri, started)
            server.settle()
            instructions_after = server.instructions.read()
            last = server.last_publish(document.uri, started)
            lines = server.stderr_since(mark)
            hot = [phase_fields(line, "[vilan phase]") for line in lines if line.startswith("[vilan phase] hot-set")]
            counters = [
                counter_fields(line, "[vilan counters] incremental")
                for line in lines
                if line.startswith("[vilan counters] incremental")
            ]
            moved = [line[len("[vilan phase] interface-moved-items "):] for line in lines
                     if line.startswith("[vilan phase] interface-moved-items")]
            verify = [line for line in lines if line.startswith("[vilan incremental] verify")]
            # The world analysis is the LAST one the keystroke ran (a further
            # platform leg or a dependent prints its own lines before it lands).
            hot_line = hot[-1] if hot else {}
            hot_set = hot_line.get("hot-set")
            counter = counters[-1] if counters else {}
            rows.append(
                {
                    "file": place["file"],
                    "keystroke": number,
                    "typed": typed,
                    "hot_set": hot_set,
                    "interface_moved": hot_line.get("interface-moved"),
                    "global_moved": hot_line.get("global-moved"),
                    "unknown_interfaces": hot_line.get("unknown-interfaces"),
                    "hot_world": hot_line.get("hot-world"),
                    "base_hits": counter.get("base-hits"),
                    "base_misses": counter.get("base-misses"),
                    "base_stores": counter.get("base-stores"),
                    "sources_walked": counter.get("sources-walked"),
                    "records_replayed": counter.get("records-replayed"),
                    "functions_checked": counter.get("functions-checked"),
                    "analyses": len(hot),
                    "instructions": (
                        instructions_after - instructions_before
                        if instructions_before is not None and instructions_after is not None
                        else None
                    ),
                    "cpu_ms": cpu_ms(server.pid) - cpu_before,
                    "errors": sum(1 for d in last[2] if d.get("severity", 1) == 1) if last else 0,
                    "moved": moved[-1] if moved else "",
                    "verify": [line.split()[3] for line in verify],
                }
            )
        undone = time.perf_counter()
        document.delete(offset - len(typed), len(typed))
        server.wait_publish(document.uri, undone)
        server.settle()
        document.close()
        server.settle()
    for companion in companions:
        companion.close()
    server.settle()
    return rows


def print_session(rows, header):
    print(header)
    print()
    print(
        "| file | # | typed so far | hot set | interface moved | global moved | unknown sigs | hot world "
        "| base hit/miss/store | sources walked | records replayed | functions checked | instructions:u (G) "
        "| analyses | errors | verify | moved items |"
    )
    print("|---|---:|---|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|---|")
    for row in rows:
        instructions = "-" if row["instructions"] is None else f"{row['instructions'] / 1e9:.2f}"
        print(
            f"| {row['file']} | {row['keystroke']} | `{row['typed']}` | {row['hot_set']} "
            f"| {row['interface_moved']} | {row['global_moved']} | {row['unknown_interfaces']} | {row['hot_world']} "
            f"| {row['base_hits']}/{row['base_misses']}/{row['base_stores']} | {row['sources_walked']} "
            f"| {row['records_replayed']} | {row['functions_checked']} | {instructions} | {row['analyses']} "
            f"| {row['errors']} | {' '.join(row['verify']) or '-'} | {row['moved'][:160]} |"
        )
    print()
    print(
        "One row per keystroke, the client entry open beside the file (world mode). `hot set` is the edited "
        "module's reverse import closure, entry included, over the package modules the world reaches; "
        "`interface moved` counts the items whose interface fingerprint (signature with the inferred return, "
        "async, contexts, platform requirement, borrows/bumps) changed since the previous analysis; `global "
        "moved` is the impl/trait/resource facts; `unknown sigs` counts functions whose signature renders an "
        "unknown type (Q10). The counters are the world analysis's (the last one the keystroke ran)."
    )


def prepare_copy(kolt, commit, scratch):
    """A scratch copy of the package: `git archive` of `commit` when the source
    is a git checkout (reproducible), else the working tree minus build output."""
    kolt = Path(kolt).resolve()
    if (kolt / ".git").exists():
        sha = subprocess.run(
            ["git", "-C", str(kolt), "rev-parse", commit], check=True, capture_output=True, text=True
        ).stdout.strip()
        target = Path(scratch) / f"kolt-{sha[:8]}"
        if not target.exists():
            archive = subprocess.run(["git", "-C", str(kolt), "archive", sha], check=True, capture_output=True).stdout
            target.mkdir(parents=True)
            with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
                tar.extractall(target, filter="data")
        copy_untracked_inputs(kolt, target)
        return target, sha
    target = Path(scratch) / "kolt-worktree"
    if target.exists():
        shutil.rmtree(target)
    shutil.copytree(
        kolt, target, ignore=shutil.ignore_patterns("dist", "worktrees", "node_modules", ".git", "*.db", "target")
    )
    return target, "(working tree)"


def prepare_source(source, scratch):
    """`--source`: a prepared tree (across a breaking release, the migrated kolt), copied as it stands minus
    build output — no git is run in it, whatever it is."""
    source = Path(source).resolve()
    target = Path(scratch) / "kolt-source"
    if target.exists():
        shutil.rmtree(target)
    shutil.copytree(
        source, target, ignore=shutil.ignore_patterns("dist", "worktrees", "node_modules", ".git", "*.db", "target")
    )
    return target


def copy_untracked_inputs(kolt, target):
    """The gitignored GENERATED inputs — kolt's `src/search-dict/` (the const pass
    reads it) and `src/lucide/` (the icon module every view imports) — copied beside
    the archive when the checkout has them; without them the copy reports errors the
    owner's tree does not (56 `cannot find 'lucide'` at v0.46.0), and a server that
    analyzes a BROKEN program stops early, so every base row reads half its true cost
    and the seal's ratios inflate (Order 49's seal 1). N208: the packages layout keeps
    the same two under `lib/` (`UNTRACKED_INPUTS`). `perf_gate.py prepare_kolt`
    carries the same list.

    A path the archive already holds is left alone, a SYMLINK included: kolt@755da23 tracks
    `src/search-dict -> ../lib/search-dict/data`, which dangles in the archive until the data is
    copied, and copying through it failed (`exists()` follows the link)."""
    for relative in UNTRACKED_INPUTS:
        source = kolt / relative
        held = target / relative
        if source.is_dir() and not (held.exists() or held.is_symlink()):
            shutil.copytree(source, target / relative)


def vilan_beside(lsp):
    """The `vilan` compiler that ships beside a `vilan-lsp` binary (the installed pair, or one build's
    `target/<profile>/`), else None."""
    found = shutil.which(lsp) or lsp
    for name in ("vilan", "vilan.exe"):
        candidate = Path(os.path.abspath(found)).with_name(name)
        if candidate.is_file():
            return str(candidate)
    return None


def unclean_copy(root, vilan, env):
    """N165: why `root` (the copy about to be edited) does not check under `vilan`: the compiler's own first
    lines, or [] when `vilan check .` exits 0. A broken program stops the analysis early, so a latency row
    measured on one is a fraction of the true cost - never a number to compare."""
    run = subprocess.run([vilan, "check", "."], cwd=root, env=env, capture_output=True, text=True)
    if run.returncode == 0:
        return []
    lines = [line for line in (run.stderr + run.stdout).splitlines() if line.strip()]
    shown = lines[:12] + ([f"... and {len(lines) - 12} more lines"] if len(lines) > 12 else [])
    return [f"`{Path(vilan).name} check .` exits {run.returncode}"] + shown


def checkout_std_above(path):
    for directory in [path, *path.parents]:
        if (directory / "vilan" / "std" / "vilan.toml").is_file():
            return directory / "vilan" / "std"
    return None


def median(values):
    values = [value for value in values if value is not None]
    return statistics.median(values) if values else float("nan")


def print_table(cold_rows, rows, header):
    def counted(values, scale, digits):
        value = median(values)
        return "-" if value != value else f"{value / scale:.{digits}f}"

    print(header)
    print()
    print(
        "| edit | CPU to diagnostics ms | CPU to idle ms | instructions:u to idle (G) | analyses "
        "| wall to diagnostics ms | errors "
        "| keystroke wall ms (hover / completion / inlay / tokens) "
        "| idle CPU ms (hover / completion / inlay / tokens) | VmHWM MB |"
    )
    print("|---|---:|---:|---:|---:|---:|---:|---|---|---:|")
    for name, cold in cold_rows.items():
        print(
            f"| {name} | {cold['diagnostics_cpu_ms']:.0f} | {cold['cpu_ms']:.0f} | | | {cold['diagnostics_ms']:.0f} "
            f"| | | | {cold['memory']['VmHWM'] / 1024:.0f} |"
        )
    for name, samples in rows.items():
        keystroke = " / ".join(f"{median([s['keystroke'][k] for s in samples]):.1f}" for k in KEYSTROKE_REQUESTS)
        settled = " / ".join(f"{median([s['settled'][k][0] for s in samples]):.2f}" for k in KEYSTROKE_REQUESTS)
        print(
            f"| {name} | {median([s['diagnostics_cpu_ms'] for s in samples]):.0f} "
            f"| {median([s['cpu_ms'] for s in samples]):.0f} "
            f"| {counted([s.get('instructions') for s in samples], 1e9, 2)} "
            f"| {counted([s.get('analyses') for s in samples], 1, 0)} "
            f"| {median([s['diagnostics_ms'] for s in samples]):.0f} "
            f"| {samples[-1]['errors']} | {keystroke} | {settled} "
            f"| {max(s['memory']['VmHWM'] for s in samples) / 1024:.0f} |"
        )
    for name, cold in cold_rows.items():
        for label, sample in zip(("first", "warm"), cold.get("references", [])):
            instructions = sample["instructions"]
            print(
                f"| {name}: Find References ({label}) | {sample['cpu_ms']:.0f} | | "
                f"{'-' if instructions is None else f'{instructions / 1e9:.2f}'} | | {sample['wall_ms']:.0f} "
                f"| {sample['locations']} locations in {sample['files']} files | | | |"
            )
    for name, samples in rows.items():
        if any(s.get("companions") for s in samples):
            print(
                f"| {name}: every open file | {median([s['all_published_cpu_ms'] for s in samples]):.0f} "
                f"| | | | {median([s['all_published_ms'] for s in samples]):.0f} "
                f"| {samples[-1]['files_republished']} files | | | |"
            )
    print()
    print("Medians over the runs. E121's targets: <10 ms on the keystroke path, <500 ms to errors.")
    print(
        "CPU is the whole server process (every thread) from the edit to the analysis's publish for the file, and "
        "to idle; instructions are user-space, every thread, edit to idle; wall includes the debounce and the "
        "machine's load. Keystroke requests are asked before the analysis lands; idle requests after it. A pause "
        "row rests until the server has been quiet for its pause; every other row resumes after 0.4 s."
    )


def callgrind_report(directory, top):
    outputs = sorted(Path(directory).glob("callgrind.out.*"), key=lambda path: path.stat().st_size)
    if not outputs:
        print("callgrind wrote no profile", file=sys.stderr)
        return
    annotated = subprocess.run(
        ["callgrind_annotate", "--inclusive=no", str(outputs[-1])], capture_output=True, text=True
    ).stdout
    lines = annotated.splitlines()
    start = next((index for index, line in enumerate(lines) if "file:function" in line), None)
    print(f"\ncallgrind (self cost, Ir) — {outputs[-1]}")
    for line in lines[: (start or 0) + top + 2] if start is not None else lines[: top + 20]:
        print(line)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sources = parser.add_mutually_exclusive_group(required=True)
    sources.add_argument("--kolt", help="the package checkout to copy (kolt), at --commit")
    sources.add_argument(
        "--source",
        help="a PREPARED tree to replay the script over, used as it stands (no git): the tip's migrated kolt "
        "across a breaking release",
    )
    parser.add_argument("--commit", default="HEAD", help="the commit to copy (git checkouts; default HEAD)")
    parser.add_argument("--lsp", default="vilan-lsp", help="the vilan-lsp binary (default: the one on PATH)")
    parser.add_argument(
        "--vilan",
        default=None,
        help="the vilan compiler the copy must check clean under before the first edit (N165; default: the "
        "`vilan` beside --lsp)",
    )
    parser.add_argument("--scratch", default=None, help="where the copy goes (default: a temp dir)")
    parser.add_argument("--std", default=None, help="VILAN_STD for the server (default: the server's own discovery)")
    parser.add_argument("--runs", type=int, default=5, help="repetitions per edit (default 5)")
    parser.add_argument("--scenario", action="append", help="run only these scenarios (by name)")
    parser.add_argument("--json", default=None, help="also write every sample here")
    parser.add_argument("--callgrind", default=None, help="profile one scenario's edit into this directory")
    parser.add_argument("--top", type=int, default=25, help="callgrind offenders to print (default 25)")
    parser.add_argument(
        "--session",
        action="store_true",
        help="M110 S0: run the scripted keystroke session (ten keystrokes in views.vl, theme.vl, model.vl and a "
        "css block, world mode) instead of the latency scenarios, and print what each keystroke re-walked and "
        "moved; the server runs with VILAN_COUNTERS=1 and VILAN_INCREMENTAL=measure unless already set",
    )
    parser.add_argument(
        "--probes",
        action="store_true",
        help="M208: run the probes instead of the latency scenarios - the client entry's cold open, a burst of "
        "ten keystrokes 80 ms apart, the keystroke-path requests asked while an analysis runs, and a switch to a "
        "second file of the same world - each followed by the server's session summary",
    )
    arguments = parser.parse_args()

    scratch = Path(arguments.scratch or os.path.join(os.environ.get("TMPDIR", "/tmp"), "vilan-lsp-latency"))
    if arguments.source:
        root = prepare_source(arguments.source, scratch)
        source = {"kind": "prepared", "path": str(Path(arguments.source).resolve())}
        described = f"the prepared tree {source['path']}"
    else:
        root, sha = prepare_copy(arguments.kolt, arguments.commit, scratch)
        source = {"kind": "commit", "sha": sha}
        described = f"kolt @{sha[:8]}"
    lsp = shutil.which(arguments.lsp) or arguments.lsp
    # The server runs in the copy, so a relative binary path is resolved here,
    # first (`--lsp target/release/vilan-lsp` named nothing from inside it).
    lsp = os.path.abspath(lsp) if os.sep in lsp else lsp
    version = subprocess.run([lsp, "--version"], capture_output=True, text=True).stdout.strip()
    env = dict(os.environ)
    if arguments.std:
        env["VILAN_STD"] = str(Path(arguments.std).resolve())
    discovered = checkout_std_above(root)
    std_note = (
        f"VILAN_STD={env['VILAN_STD']}"
        if "VILAN_STD" in env
        else (f"std discovered at {discovered} (an ancestor checkout)" if discovered else "the server's embedded std")
    )
    vilan = (
        (os.path.abspath(arguments.vilan) if os.sep in arguments.vilan else shutil.which(arguments.vilan))
        if arguments.vilan
        else vilan_beside(lsp)
    )
    if vilan is None:
        raise SystemExit(
            f"cannot find the `vilan` compiler beside {lsp}: pass --vilan, the compiler the copy of {described} "
            "must check clean under before any edit (N165). Nothing was run."
        )
    broken = unclean_copy(root, vilan, env)
    if broken:
        raise SystemExit(
            f"the copy of {described} does not check clean under {vilan}:\n  "
            + "\n  ".join(broken)
            + "\nA measurement of a broken program is not a measurement (the server stops early on one): "
            "carry the package's generated inputs (src/lucide and src/search-dict, or lib/lucide/src/icons and "
            "lib/search-dict/data) into the source, or pass the commit/tree that checks under this compiler. "
            "Nothing was run."
        )
    layout = detect_layout(root)
    table = LAYOUTS[layout]
    print(f"layout: {layout}", file=sys.stderr)
    described = f"{described}, {layout} layout"
    if arguments.session:
        return run_session_main(arguments, root, described, lsp, version, env, scratch, std_note, table)
    if arguments.probes:
        return run_probes_main(arguments, root, described, lsp, version, env, scratch, std_note, table, layout)
    every = table["scenarios"]
    scenarios = [s for s in every if not arguments.scenario or s["name"] in arguments.scenario]
    if not scenarios:
        raise SystemExit(f"no scenario named {arguments.scenario}; the names: {[s['name'] for s in every]}")
    # N174: a scenario whose anchors are missing is SKIPPED by name, with the reason in the log and
    # `skipped` in the JSON; the others run. (It used to refuse the whole run, which left Order 51's seal
    # with no LSP rows at all until two scenarios were left out by hand.) The seal reads the list: a
    # skipped MANDATE row is red there, an informational one a note.
    skipped = {}
    for name in arguments.scenario or []:
        if name not in {s["name"] for s in every}:
            skipped[name] = [f"{name}: no scenario of that name (the names: {[s['name'] for s in every]})"]
    scenarios, anchors_missing = split_by_anchors(root, [settled(root, scenario) for scenario in scenarios])
    skipped.update(anchors_missing)
    for name, reasons in skipped.items():
        print(f"SKIPPED {name}: " + "; ".join(reasons), file=sys.stderr)
    if not scenarios:
        raise SystemExit(
            f"the edit script does not land in {described}:\n  "
            + "\n  ".join(problem for reasons in skipped.values() for problem in dict.fromkeys(reasons))
            + "\nNothing was run. Pass the commit the script names, or leave the scenario out with --scenario."
        )

    command = [lsp]
    if arguments.callgrind:
        Path(arguments.callgrind).mkdir(parents=True, exist_ok=True)
        out = Path(arguments.callgrind).resolve() / "callgrind.out.%p"
        command = ["valgrind", "--tool=callgrind", "--instr-atstart=no", f"--callgrind-out-file={out}", lsp]
        scenarios = scenarios[:1]
        arguments.runs = 1

    # The server prints one `lsp-context` line per analysis under this
    # variable — the analysis count per edit (E244). It writes to stderr only.
    env.setdefault("VILAN_PHASE_TIMING", "1")
    load_before = load_average()
    server = Server(command, root, env, scratch / "vilan-lsp.stderr")
    print(f"server pid {server.pid}: {' '.join(command)}", file=sys.stderr)
    try:
        server.request(
            "initialize",
            {
                "processId": os.getpid(),
                "rootUri": root.resolve().as_uri(),
                "capabilities": {
                    "textDocument": {
                        "publishDiagnostics": {},
                        "hover": {"contentFormat": ["markdown", "plaintext"]},
                        "completion": {"completionItem": {"snippetSupport": True}},
                        "inlayHint": {},
                        "semanticTokens": {"requests": {"full": True}, "formats": ["relative"], "tokenTypes": [], "tokenModifiers": []},
                    },
                    "workspace": {"inlayHint": {"refreshSupport": True}, "semanticTokens": {"refreshSupport": True}},
                },
            },
        )
        server.notify("initialized", {})
        # E244: attached once the server's threads exist; threads it spawns
        # later inherit the counter.
        server.instructions = InstructionCounter(server.pid)
        cold_rows, rows = {}, {}
        for scenario in scenarios:
            print(f"  {scenario['name']} ...", file=sys.stderr)
            cold, scenario_rows = run_scenario(
                server, root, scenario, arguments.runs, callgrind=bool(arguments.callgrind)
            )
            companions = len(scenario.get("also_open", []))
            suffix = f" (beside {companions} open importers)" if companions else ""
            cold_rows[f"open {scenario['file']}{suffix}"] = cold
            rows.update(scenario_rows)
        if arguments.callgrind:
            subprocess.run(["callgrind_control", "-d", str(server.pid)], capture_output=True)
    finally:
        server.stop()
    header = (
        f"vilan-lsp latency — {version} on {described} ({std_note}); "
        f"{arguments.runs} run(s) per edit; loadavg {load_before} before, {load_average()} after; "
        f"{os.cpu_count()} cores"
    )
    print_table(cold_rows, rows, header)
    print_outliers(rows)
    if skipped:
        print()
        print("SKIPPED (anchors missing in this source; not measured): " + ", ".join(skipped))
    if arguments.json:
        Path(arguments.json).write_text(
            json.dumps(
                {
                    "header": header,
                    "source": source,
                    "layout": layout,
                    "open": cold_rows,
                    "edits": rows,
                    "skipped": list(skipped),
                    "skipped_reasons": skipped,
                },
                indent=1,
            )
        )
    if arguments.callgrind:
        callgrind_report(arguments.callgrind, arguments.top)


def start_server(command, root, env, scratch):
    server = Server(command, root, env, scratch / "vilan-lsp.stderr")
    print(f"server pid {server.pid}: {' '.join(command)}", file=sys.stderr)
    server.request(
        "initialize",
        {
            "processId": os.getpid(),
            "rootUri": root.resolve().as_uri(),
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "completion": {"completionItem": {"snippetSupport": True}},
                    "inlayHint": {},
                    "semanticTokens": {"requests": {"full": True}, "formats": ["relative"], "tokenTypes": [], "tokenModifiers": []},
                },
                "workspace": {"inlayHint": {"refreshSupport": True}, "semanticTokens": {"refreshSupport": True}},
            },
        },
    )
    server.notify("initialized", {})
    server.instructions = InstructionCounter(server.pid)
    return server


def run_session_main(arguments, root, described, lsp, version, env, scratch, std_note, table):
    session = table["session"]
    problems = []
    for place in session:
        text = (root / place["file"]).read_text()
        count = text.count(place["anchor"][0])
        if count != 1:
            problems.append(f"{place['file']}: the session anchor {place['anchor'][0]!r} occurs {count} times")
    if problems:
        raise SystemExit("the session does not land in " + described + ":\n  " + "\n  ".join(problems))
    env.setdefault("VILAN_PHASE_TIMING", "1")
    env.setdefault("VILAN_COUNTERS", "1")
    env.setdefault("VILAN_INCREMENTAL", "measure")
    load_before = load_average()
    server = start_server([lsp], root, env, scratch)
    try:
        rows = run_session(server, root, session, table["companions"])
    finally:
        server.stop()
    header = (
        f"vilan-lsp keystroke session (M110 S0) — {version} on {described} ({std_note}); "
        f"VILAN_INCREMENTAL={env['VILAN_INCREMENTAL']}; loadavg {load_before} before, {load_average()} after"
    )
    print_session(rows, header)
    if arguments.json:
        Path(arguments.json).write_text(json.dumps({"header": header, "session": rows}, indent=1))


# --- M208's probes (`--probes`) -------------------------------------------------------


def session_summary(server):
    """The server's session summary (`vilan.logSessionSummary`, E174), which it writes to the client's
    log before it answers the command: the whole text and its `name=value` fields (`started`, `landed`,
    `cancelled`, `base_cache_worlds`, `base_cache_weight`, `total` (lsp-index ms), ...). Empty for a
    server that does not declare the command."""
    seen = len(server.log_messages)
    try:
        server.request("workspace/executeCommand", {"command": "vilan.logSessionSummary", "arguments": []}, timeout=60)
    except (RuntimeError, TimeoutError):
        return {"text": "", "fields": {}}
    # The summary is a `window/logMessage` the server sends before it answers, but the two travel
    # separately and the answer can arrive first: wait (bounded) for the message itself.
    deadline = time.perf_counter() + 5
    text = ""
    while not text and time.perf_counter() < deadline:
        text = next((message for message in server.log_messages[seen:] if message.startswith("session trace")), "")
        if not text:
            time.sleep(0.01)
    fields = {}
    for word in text.split():
        if "=" in word:
            name, value = word.split("=", 1)
            fields.setdefault(name, value)
    return {"text": text, "fields": fields}


def analysis_counts(summary):
    """(started, landed, cancelled) from a session summary, None where it carries none."""
    fields = summary["fields"]
    try:
        return tuple(int(fields[name]) for name in ("started", "landed", "cancelled"))
    except (KeyError, ValueError):
        return None


def counts_since(before, after):
    if before is None or after is None:
        return None
    return {name: late - early for name, early, late in zip(("started", "landed", "cancelled"), before, after)}


def open_and_settle(server, document):
    opened = time.perf_counter()
    document.open()
    server.wait_publish(document.uri, opened)
    server.settle()


def instructions_between(before, after):
    return after - before if before is not None and after is not None else None


def probe_open(server, root, probe, runs):
    """The probe's file opened with nothing else open: CPU to its last publish and to idle,
    instructions, and the analyses it ran."""
    document = Document(server, root / probe["file"])
    cpu_before = cpu_ms(server.pid)
    instructions_before = server.instructions.read()
    mark = server.stderr_mark()
    opened = time.perf_counter()
    document.open()
    server.wait_publish(document.uri, opened)
    settled_at = server.settle()
    last = server.last_publish(document.uri, opened)
    record = phase_record(server.stderr_since(mark))
    sample = {
        "diagnostics_ms": (last[0] - opened) * 1000,
        "diagnostics_cpu_ms": last[3] - cpu_before,
        "cpu_ms": cpu_ms(server.pid) - cpu_before,
        "settle_ms": (settled_at - opened) * 1000,
        "instructions": instructions_between(instructions_before, server.instructions.read()),
        "analyses": record["analyses"],
        "phase": record["phase"],
        "errors": sum(1 for diagnostic in last[2] if diagnostic.get("severity", 1) == 1),
        "memory": memory_kb(server.pid),
        "status": analysis_status(server, document),
    }
    document.close()
    server.settle()
    return [sample]


def analysis_status(server, document):
    """The status line's answer for a document (`vilan/analysisPlatform`, E247): the world it is analysed in
    and the analysis's size (`work`: files, entities, impls), or None from a server without it."""
    try:
        status, _ = server.request("vilan/analysisPlatform", {"uri": document.uri}, timeout=60)
    except (RuntimeError, TimeoutError):
        return None
    return status


def probe_burst(server, root, probe, runs):
    """(a) The probe's keystrokes typed `interval` seconds apart into its file: from the LAST keystroke to the
    last publish for the file, the CPU and instructions from the first keystroke to idle, the analyses the
    server started, landed and cancelled (its session summary, before and after), and the publishes the
    file got while the burst was typed."""
    document = Document(server, root / probe["file"])
    open_and_settle(server, document)
    offset = anchor_offset(document.text, probe["edit"], probe, "edit")
    samples = []
    for _ in range(runs):
        counts_before = analysis_counts(session_summary(server))
        server.settle()
        cpu_before = cpu_ms(server.pid)
        instructions_before = server.instructions.read()
        mark = server.stderr_mark()
        started = time.perf_counter()
        typed = 0
        for index, keystroke in enumerate(probe["keystrokes"]):
            delay = started + index * probe["interval"] - time.perf_counter()
            if delay > 0:
                time.sleep(delay)
            document.insert(offset + typed, keystroke)
            typed += len(keystroke)
        last_keystroke = time.perf_counter()
        server.wait_publish(document.uri, last_keystroke)
        settled_at = server.settle()
        last = server.last_publish(document.uri, last_keystroke)
        with server.publish_ready:
            during = sum(1 for entry in server.publishes if started < entry[0] <= last_keystroke and entry[1] == document.uri)
        record = phase_record(server.stderr_since(mark))
        samples.append({
            "burst_ms": (last_keystroke - started) * 1000,
            "last_keystroke_to_diagnostics_ms": (last[0] - last_keystroke) * 1000,
            "last_keystroke_to_diagnostics_cpu_ms": last[3] - cpu_before,
            "cpu_ms": cpu_ms(server.pid) - cpu_before,
            "settle_after_last_ms": (settled_at - last_keystroke) * 1000,
            "instructions": instructions_between(instructions_before, server.instructions.read()),
            "analyses_landed_phase_lines": record["analyses"],
            "publishes_during_burst": during,
            "analyses": counts_since(counts_before, analysis_counts(session_summary(server))),
            "errors": sum(1 for diagnostic in last[2] if diagnostic.get("severity", 1) == 1),
            "phase": record["phase"],
        })
        undone = time.perf_counter()
        document.delete(offset, typed)
        server.wait_publish(document.uri, undone)
        server.settle()
    document.close()
    server.settle()
    return samples


def probe_inflight(server, root, probe, runs, threshold_ms=250.0):
    """(b) + (d): one keystroke, then, once the server's CPU since the edit passes `threshold_ms` (past the
    debounce: the keystroke's own handling costs far less, so an analysis is RUNNING; 50 ms was crossed
    before the analysis began on kolt), the four keystroke-path requests in turn - hover at the probe's
    (far) anchor, completion, inlay hints, semantic tokens - each one's wall, and whether it was answered
    before the analysis's publish landed. `in_flight` is false when the analysis landed before the CPU
    passed the threshold (the requests then measure a settled server)."""
    document = Document(server, root / probe["file"])
    open_and_settle(server, document)
    samples = []
    for _ in range(runs):
        at = anchor_offset(document.text, probe["edit"], probe, "edit")
        cpu_before = cpu_ms(server.pid)
        started = time.perf_counter()
        document.insert(at, probe["text"])
        deadline = started + 10
        while cpu_ms(server.pid) - cpu_before < threshold_ms and time.perf_counter() < deadline:
            time.sleep(0.005)
        asked_at = time.perf_counter()
        answers = {}
        for kind in KEYSTROKE_REQUESTS:
            wall = document.ask(kind, probe)
            answers[kind] = {"wall_ms": wall * 1000, "answered_at": time.perf_counter()}
        server.settle()
        last = server.last_publish(document.uri, started)
        landed = last[0] if last else None
        samples.append({
            "waited_for_analysis_ms": (asked_at - started) * 1000,
            "in_flight": landed is None or landed > asked_at,
            "diagnostics_ms": (landed - started) * 1000 if landed else None,
            "requests": {
                kind: {
                    "wall_ms": answer["wall_ms"],
                    "before_landing": landed is None or answer["answered_at"] < landed,
                }
                for kind, answer in answers.items()
            },
        })
        undone = time.perf_counter()
        document.delete(at, len(probe["text"]))
        server.wait_publish(document.uri, undone)
        server.settle()
    document.close()
    server.settle()
    return samples


def probe_switch(server, root, probe, runs):
    """(c) The `prime` file opened and edited (a keystroke and its undo), then - with it still open - the
    probe's file opened and edited `runs` times: the open's cold row and every edit's sample, run 1 being
    the first keystroke after the switch."""
    prime = probe["prime"]
    first = Document(server, root / prime["file"])
    open_and_settle(server, first)
    at = anchor_offset(first.text, prime["edit"], {"name": probe["name"], "file": prime["file"]}, "edit")
    for change in (lambda: first.insert(at, prime["text"]), lambda: first.delete(at, len(prime["text"]))):
        changed = time.perf_counter()
        change()
        server.wait_publish(first.uri, changed)
        server.settle()
    cold, rows = run_scenario(server, root, probe, runs)
    first.close()
    server.settle()
    return {"open": cold, "edits": rows[probe["name"]]}


PROBE_KINDS = {"open": probe_open, "burst": probe_burst, "inflight": probe_inflight, "switch": probe_switch}


def print_probes(results, header):
    print(header)
    print()
    for probe, samples in results:
        kind = probe["kind"]
        print(f"### {probe['name']} ({kind}, {probe['file']})")
        print()
        if kind == "open":
            for sample in samples:
                instructions = sample["instructions"]
                print(
                    f"CPU to diagnostics {sample['diagnostics_cpu_ms']:.0f} ms, to idle {sample['cpu_ms']:.0f} ms, "
                    f"wall {sample['diagnostics_ms']:.0f} ms, "
                    f"{'-' if instructions is None else f'{instructions / 1e9:.2f} G'} instructions:u, "
                    f"{sample['analyses']} analyses, {sample['errors']} errors, "
                    f"VmHWM {sample['memory']['VmHWM'] / 1024:.0f} MB"
                )
                work = (sample.get("status") or {}).get("work")
                if work:
                    print(f"analysis size: {work['files']} files, {work['entities']} entities, {work['impls']} impls")
        elif kind == "burst":
            print("| run | burst ms | last key to diagnostics ms (wall) | CPU to idle ms | instructions:u (G) "
                  "| started / landed / cancelled | publishes during burst |")
            print("|---:|---:|---:|---:|---:|---|---:|")
            for number, sample in enumerate(samples, start=1):
                analyses = sample["analyses"]
                shown = "-" if analyses is None else f"{analyses['started']} / {analyses['landed']} / {analyses['cancelled']}"
                instructions = sample["instructions"]
                print(
                    f"| {number} | {sample['burst_ms']:.0f} | {sample['last_keystroke_to_diagnostics_ms']:.0f} "
                    f"| {sample['cpu_ms']:.0f} | {'-' if instructions is None else f'{instructions / 1e9:.2f}'} "
                    f"| {shown} | {sample['publishes_during_burst']} |"
                )
        elif kind == "inflight":
            print("| run | in flight | asked after ms | hover ms | completion ms | inlay ms | tokens ms "
                  "| diagnostics landed ms |")
            print("|---:|---|---:|---:|---:|---:|---:|---:|")
            for number, sample in enumerate(samples, start=1):
                cells = " | ".join(
                    f"{sample['requests'][kind]['wall_ms']:.1f}"
                    + ("" if sample["requests"][kind]["before_landing"] else " (after landing)")
                    for kind in KEYSTROKE_REQUESTS
                )
                landed = sample["diagnostics_ms"]
                print(
                    f"| {number} | {'yes' if sample['in_flight'] else 'no'} | {sample['waited_for_analysis_ms']:.0f} "
                    f"| {cells} | {'-' if landed is None else f'{landed:.0f}'} |"
                )
        else:
            print_table({f"open {probe['file']} beside {probe['prime']['file']}": samples["open"]},
                        {probe["name"]: samples["edits"]}, "Run 1 is the first keystroke after the switch.")
            for number, sample in enumerate(samples["edits"], start=1):
                instructions = sample.get("instructions")
                print(f"- run {number}: CPU to diagnostics {sample['diagnostics_cpu_ms']:.0f} ms, "
                      f"{'-' if instructions is None else f'{instructions / 1e9:.2f} G'} instructions:u, "
                      f"{sample.get('analyses')} analyses")
        print()


def run_probes_main(arguments, root, described, lsp, version, env, scratch, std_note, table, layout):
    every = table["probes"]
    chosen = [probe for probe in every if not arguments.scenario or probe["name"] in arguments.scenario]
    if not chosen:
        raise SystemExit(f"no probe named {arguments.scenario}; the names: {[probe['name'] for probe in every]}")
    chosen = [settled(root, probe) for probe in chosen]
    problems = []
    for probe in chosen:
        places = [probe] + ([dict(probe["prime"], name=probe["name"])] if "prime" in probe else [])
        for place in places:
            if "edit" in place:
                problems.extend(scenario_problems(root, dict(place, text=place.get("text", ""))))
            elif not (root / place["file"]).is_file():
                problems.append(f"{probe['name']}: cannot read {place['file']}")
    if problems:
        raise SystemExit("the probes do not land in " + described + ":\n  " + "\n  ".join(problems))
    env.setdefault("VILAN_PHASE_TIMING", "1")
    load_before = load_average()
    server = start_server([lsp], root, env, scratch)
    results = []
    try:
        for probe in chosen:
            print(f"  {probe['name']} ...", file=sys.stderr)
            samples = PROBE_KINDS[probe["kind"]](server, root, probe, arguments.runs)
            results.append((probe, samples))
            probe["summary_after"] = session_summary(server)["text"]
    finally:
        server.stop()
    header = (
        f"vilan-lsp probes (M208) — {version} on {described} ({std_note}); {arguments.runs} run(s) per probe; "
        f"loadavg {load_before} before, {load_average()} after; {os.cpu_count()} cores"
    )
    print_probes(results, header)
    if arguments.json:
        Path(arguments.json).write_text(json.dumps(
            {"header": header, "layout": layout,
             "probes": [{"probe": probe, "samples": samples} for probe, samples in results]},
            indent=1, default=str))


if __name__ == "__main__":
    main()
