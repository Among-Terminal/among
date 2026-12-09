# Pane integration

User controls are documented in [panes and workspaces](https://among-terminal.github.io/panes/).

## Layout and process ownership

Keep terminal instances in the pane map when `rebuild_panes` in
[app.rs](../src/app.rs) reparents widgets. Rebuilding a container must not respawn
the shell or discard independently managed header content in
[pane.rs](../src/pane.rs).

`WorkspaceSet::move_pane_between` in [workspace.rs](../src/workspace.rs) prepares
the destination and surviving source on copies before committing either.
Preserve this refusal boundary for stale drag targets, and resolve the destination
by its stable reference after removing an empty source workspace.

Directory inheritance during splitting must use the source pane's known cwd;
spawn confirmation and later OSC 7 updates follow the
[session storage contract](sessions.md#saving-and-restoring).

## Divider resizing

A divider dragged with the pointer moves in whole terminal cells of the terminal
inside the pane before it and leaves at least one whole column or row visible on
each side while the split can hold two cells. The floor counts each side's own
chrome — border, header and any visible footer — so the frame is positioned for
the terminal to get whole cells rather than for the frame to be a multiple of a
cell. In a right-to-left horizontal split the visible handle is hit-tested at
its mirrored position. The application drives that drag itself: GTK's own
divider drag cannot be snapped without a second position writer, so the pointer
sequence is claimed on the pane area and the position is set from the snapped
value. The paned's keyboard action, cursor and accessibility stay in place.

A transient hint beside the divider shows the leading terminal's share and its
own column and row count while the drag is in progress; the pane's chrome is
excluded, so the count is what the terminal actually shows. The hint is not
interactive and is hidden when the drag ends. Double-clicking a divider returns
that split to an even division.

The keyboard resize step keeps its 5% step but stops at the same one-cell
minimum, so pointer and keyboard agree. When the nominal step would round back
into the cell the divider is already on, the step advances to the next legal
boundary in the requested direction instead of asking for the same position
again. See `size::snap_position` and `size::stepped_position` in
[size.rs](../src/size.rs) and `install_divider_pointer` in
[app.rs](../src/app.rs).

## Header and expansion invariants

The host owns the permanent `#N` identity label and workspace terminal counts.
Programs set the terminal title through OSC escapes. Plugin content shares the
header with that title and cannot replace it.
An empty plugin footer is hidden. An absent title displays `Terminal N`.
Title-change markers and bell unread state have separate lifecycles.

Expansion changes rendering without changing the layout tree or restarting
terminals. Restore reconstructs the same nested divider positions. Directional
focus stays on the expanded pane, and splitting is refused until restoration.
Other workspaces keep their expansion state independently.

The [expansion controls](https://among-terminal.github.io/panes/#expanding-a-pane)
define Restore button visibility, header geometry and focus behavior.
Restoring a hidden sibling for desktop notification activation must
not acknowledge other terminals' indicators. An activation for a closed terminal
or previous process instance only raises the window.

## Pending pane drop

While a pane is dragged, the half of the target pane that would receive it is
shaded above the terminal, with a two-pixel boundary line on the divider the
drop would create. The shade is a non-interactive overlay layer inside the pane
frame: a frame-level tint is hidden by the opaque terminal, which is why the
left and right halves were previously visible only in the header strip.

The four zones follow the nearest edge. The indication clears when the pointer
moves to a different edge, leaves the pane, ends the drag, is cancelled with
Escape or is committed as a drop. See `apply_drop_side` and the shade in
[pane.rs](../src/pane.rs), and the `.pane-drop-shade` rules in `data/among.css`.

## Menu and link ownership

Keep the pane and URI captured by [context_menu.rs](../src/context_menu.rs)
bound to one invocation. Invalidate that invocation before layout changes in
[app.rs](../src/app.rs), so stale callbacks cannot act on a replacement pane.
Menu actions must call shared pane operations independently of accelerator
bindings and delegate clipboard and selection operations to VTE.

[links.rs](../src/links.rs) owns URI parsing and launch eligibility for both the
menu and Ctrl+click. Preserve explicit-hyperlink precedence and the scheme,
length and control-character checks in `Link::parse`. Keep desktop dispatch
asynchronous through `GtkUriLauncher`; never pass a terminal-supplied URI to a
shell.

## Scroll calibration

The application leaves mouse-wheel amounts to VTE, about a tenth of the pane's
rows per click. Its touchpad controller
converts surface distance to text rows independently of pane height; VTE's
unadjusted surface handling scaled the distance with the pane's rows. Keep
wheel input and terminal-owned full-screen scrolling outside this correction.
Each pane owns its scroll position. See `src/pane.rs`, `surface_scroll_lines`
and `scroll_terminal`, and the scroll-calibration checks in [testing](testing.md).

## Interface diagnostics

Actions and plugin notifications do not create bottom pop-up messages.
Diagnostics go to stderr; Settings also reports storage warnings. Explicit
plugin header, footer and sidebar content remains independent of these messages.
