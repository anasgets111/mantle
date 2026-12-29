---@meta
-- The four surface roles (ADR-0040), one constructor each. `shell.lua` returns the set, re-read on
-- every reload (ADR-0038). A root takes `rect`'s node and box properties but placement, plus its own topology.
--
-- GENERATED on `nodes.lua`'s terms. Structural fields, the ones without `Bound` (`id`, `layer`,
-- `anchor`, `output`, `namespace`, a popup's `parent`), refuse a `Signal`: they are read once per
-- evaluation (ADR-0216).

---A surface table, as one of the constructors below returns it: what `shell.lua` returns.
---@class Surface
---@field [string] any

---A rectangle in logical pixels.
---@class Rect
---@field x number
---@field y number
---@field width number
---@field height number

---The modifier keys held on the seat's keyboard, as `on_key` and the pointer handlers receive them.
---@class Modifiers
---@field ctrl boolean
---@field shift boolean
---@field alt boolean
---@field super boolean

---What the compositor said of a scroll, as `on_wheel` and `on_wheel_x` receive it. A field it did not send is `nil`.
---@class WheelScroll
---@field source? "wheel"|"finger"|"continuous" What scrolled: a mouse wheel, fingers on a touchpad, or another device without steps, such as a trackpoint.
---@field inverted? boolean `true` when the motion of the hand is the reverse of `steps`, as under natural scrolling.

---A key release, as `on_key_release` receives it.
---@class KeyRelease
---@field name string The xkb keysym name the active layout gives the key: `"a"`, `"A"` with Shift, `"Return"`, `"Escape"`, `"space"`, `"Down"`, `"Page_Down"`, `"F5"`, `"KP_Enter"`. Case matters; the names `mantle input key` accepts.
---@field text? string What the key types, `nil` for a key that types nothing, such as Return, an arrow or any chord with Ctrl, Alt or Super (AltGr still types).
---@field modifiers Modifiers Held modifiers.

---A key press, as `on_key` receives it.
---@class KeyPress: KeyRelease
---@field repeat boolean `true` for an auto-repeat, not the first press.

---Files, links or text dropped from another app, as `on_drop` receives it.
---@class Drop
---@field files string[] The dropped local files as absolute paths, decoded from their `file://` URIs.
---@field uris string[] Every URI dropped, as sent: `file://` ones and links such as `https://`.
---@field text? string Dropped plain text, `nil` for a URI drop.
---@field rect Rect The `on_drop` node's surface-local box.
---@field pointer { x: number, y: number } Where the drop landed, node-local, unclamped.

---What `on_drag_out` offers another app: at least one of `files`, `uris` and `text`, as a copy.
---@class DragOut
---@field files? string[] Absolute paths, sent as `file://` URIs. Whether they exist is not checked.
---@field uris? string[] Links such as `https://`, each with a scheme, sent after the files.
---@field text? string Plain text, for receivers that take no files or links.
---@field on_end? fun(result: "dropped"|"cancelled") Runs once when the drag ends, even if the node is gone or the config reloaded.
---@alias PopupAnchor "top"|"bottom"|"left"|"right"|"top_left"|"top_right"|"bottom_left"|"bottom_right"|"center"

---@alias PanelAnimations { accessible_name?: Animation, anchor?: Animation, autofocus?: Animation, background?: Animation, blend?: Animation, border_color?: Animation, border_dash?: Animation, border_dash_offset?: Animation, border_width?: Animation, child?: Animation, clip?: Animation, compositor_blur?: Animation, corner_shape?: Animation, corner_smoothing?: Animation, cursor?: Animation, drop_hover?: Animation, effect?: Animation, exclusive_zone?: Animation, focus_ring?: Animation, focus_target?: Animation, focus_visible?: Animation, focused?: Animation, geometry?: Animation, height?: Animation, hittable?: Animation, hover?: Animation, id?: Animation, inhibit_shortcuts?: Animation, keyboard_interactivity?: Animation, layer?: Animation, margin?: Animation, mask?: Animation, max_height?: Animation, max_width?: Animation, min_height?: Animation, min_width?: Animation, namespace?: Animation, on_click?: Animation, on_double_click?: Animation, on_drag?: Animation, on_drag_out?: Animation, on_drop?: Animation, on_escape?: Animation, on_hover?: Animation, on_key?: Animation, on_key_release?: Animation, on_press?: Animation, on_wheel?: Animation, on_wheel_x?: Animation, opacity?: Animation, origin?: Animation, output?: Animation, padding?: Animation, pointer?: Animation, radius?: Animation, reset_on_close?: Animation, ring?: Animation, rotate?: Animation, scale?: Animation, settled?: Animation, shadow_mode?: Animation, shadows?: Animation, shape?: Animation, submits_secure?: Animation, translate?: Animation, visible?: Animation, width?: Animation, exit?: Exit, move?: MoveAnimation, [string]: "no such property" }
---@class PanelProps: NodeBase, BoxBase
---@field animate? PanelAnimations|Bound Tween named properties to each newly resolved value without running Lua (ADR-0145). `move` eases a matched node to its new parent-relative layout position; an ancestor that shifts needs its own `move`. `exit` runs after removal. Only a node already on screen animates, unless an entry has `from`.
---@field id string Required. The surface's identity across reloads, unique among surfaces. A `panel`'s or `lock`'s per-output instances are `"{id}@{output}"`; `output = "active"` keeps the bare `id`.
---@field layer "background"|"bottom"|"top"|"overlay" Required. Stacking level, bottom to top. `"overlay"` draws over fullscreen windows.
---@field anchor? { top?: boolean, bottom?: boolean, left?: boolean, right?: boolean, [string]: "no such property" } Default: all `false`. Edges to pin to; an absent edge is `false`. None pinned centres the surface; one edge centres it along that edge.
---@field output? string Default `"all"`. A connector name, `"all"`, or `"active"`: one instance on the output the compositor picks at each show, refusing a `"NN%"` size and a function `child` (ADR-0246). An unknown connector warns and creates nothing.
---@field namespace? string Default `"mantle-{id}"`. The layer namespace compositor rules match (Hyprland `layerrule`, niri `layer-rule`).
---@field width? Length|Bound `[0, 8192]`, default: content. Omitted measures content unless both edges of that axis are anchored; then the compositor spans the surface and its configured extent fills the root too. `"NN%"` is of the output. `max_width`/`max_height` cap the root.
---@field height? Length|Bound `[0, 8192]`, default: content. As `width`, against `top`/`bottom`. `"fill"` without both edges of its axis anchored is a protocol error: the surface stays hidden with a warning.
---@field exclusive_zone? boolean|integer|"ignore"|Bound Default `false`. `false` reserves nothing, a positive integer reserves that many px (`0` and `-1` are refused: write `false` or `"ignore"`), `"ignore"` also overlaps others' zones. `true` reserves the configured height when exactly one of `top`/`bottom` is anchored and `left`/`right` match (both or neither), the width in the transposed case, else nothing.
---@field keyboard_interactivity? "none"|"on_demand"|"exclusive"|Bound Default `"none"`. Whether it takes the keyboard.
---@field margin? number|Edges|Bound Default `0`. Offset from the anchored edges, not layout margin; one on an edge the panel is not anchored to does nothing.
---@field visible? boolean|Bound Default `true`. Hiding destroys the layer surface; showing recreates it (ADR-0088).
---@field child? Node|fun(output: string): Node?|Bound The one root node. A function runs per output instance with its connector name (ADR-0121); `nil` leaves that instance empty.
---@field inhibit_shortcuts? boolean|Bound Default `false`. While this surface has the keyboard, asks the compositor for the keys it binds as shortcuts, so a keybind recorder hears them in `on_key`. Give it a cancel button and a timeout: the user's own shortcuts stop working. The compositor may refuse, and the config cannot tell.
---@field on_escape? fun() Escape pressed while this surface or a popup under it has the keyboard and no focused field took it: a field with text to clear or an `on_cancel` keeps its own Escape. Once per press; the innermost shown popup declaring it wins, with no order promised among sibling popups. Never on a surface without `keyboard_interactivity`.
---@field reset_on_close? (StateSignal<any>|ScrollSignal)[] Default `{}`. `state` and `scroll` handles written back when this surface stops being shown: `visible` turning false, a reload removing it, its last output leaving, or its parent closing (a popup). A state returns to its declared `initial`, running its `on_change`; a scroll to the top. Anything else in the list fails the evaluation (ADR-0289).

---@alias WindowAnimations { accessible_name?: Animation, app_id?: Animation, autofocus?: Animation, background?: Animation, blend?: Animation, border_color?: Animation, border_dash?: Animation, border_dash_offset?: Animation, border_width?: Animation, child?: Animation, clip?: Animation, compositor_blur?: Animation, corner_shape?: Animation, corner_smoothing?: Animation, cursor?: Animation, decorations?: Animation, drop_hover?: Animation, effect?: Animation, focus_ring?: Animation, focus_target?: Animation, focus_visible?: Animation, focused?: Animation, geometry?: Animation, geometry_inset?: Animation, height?: Animation, hittable?: Animation, hover?: Animation, id?: Animation, inhibit_shortcuts?: Animation, mask?: Animation, max_height?: Animation, max_size?: Animation, max_width?: Animation, min_height?: Animation, min_size?: Animation, min_width?: Animation, on_click?: Animation, on_close_request?: Animation, on_double_click?: Animation, on_drag?: Animation, on_drag_out?: Animation, on_drop?: Animation, on_escape?: Animation, on_hover?: Animation, on_key?: Animation, on_key_release?: Animation, on_press?: Animation, on_wheel?: Animation, on_wheel_x?: Animation, opacity?: Animation, origin?: Animation, padding?: Animation, pointer?: Animation, radius?: Animation, reset_on_close?: Animation, ring?: Animation, rotate?: Animation, scale?: Animation, settled?: Animation, shadow_mode?: Animation, shadows?: Animation, shape?: Animation, submits_secure?: Animation, title?: Animation, translate?: Animation, visible?: Animation, width?: Animation, exit?: Exit, move?: MoveAnimation, [string]: "no such property" }
---@class WindowProps: NodeBase, BoxBase
---@field animate? WindowAnimations|Bound Tween named properties to each newly resolved value without running Lua (ADR-0145). `move` eases a matched node to its new parent-relative layout position; an ancestor that shifts needs its own `move`. `exit` runs after removal. Only a node already on screen animates, unless an entry has `from`.
---@field id string Required. The surface's identity across reloads, unique among surfaces. A `panel`'s or `lock`'s per-output instances are `"{id}@{output}"`; `output = "active"` keeps the bare `id`.
---@field title? string|Bound Default `""`. The window title.
---@field app_id? string|Bound Default `"mantle-{id}"`. What compositor window rules match.
---@field min_size? { width: number, height: number, [string]: "no such property" }|Bound `[0, 8192]`. Advisory; layout does not enforce it. Both keys required, `0` leaves an axis unconstrained. Also the opening size when the compositor leaves it to the client, else 640x480.
---@field max_size? { width: number, height: number, [string]: "no such property" }|Bound `[0, 8192]`. Advisory, as `min_size`. A non-zero axis below `min_size`'s is refused; also clamps the opening size.
---@field decorations? "server"|"client"|Bound Default `"server"`. Who draws the window's frame: `"server"` asks the compositor for its decorations, `"client"` leaves the frame to the app. A compositor without `zxdg_decoration_manager_v1` always leaves it to the app; `toplevel(id):state().decoration` says which was chosen.
---@field geometry_inset? number|Edges|Bound `[0, 256]`, default `0`. Room around the window's frame for its shadow, rounded to whole px: the root fills the frame plus this band, and the compositor sizes, tiles and snaps by the frame alone. Sizes from the compositor and `min_size`/`max_size` are the frame's. A number sets all four edges.
---@field on_close_request? fun() The user asked to close. The window stays open until the config sets `visible = false`; without a handler a close request does nothing.
---@field visible? boolean|Bound Default `true`. Opens and closes the window; state and `id` survive (ADR-0049).
---@field width? Length|Bound `[0, 8192]`, default: fill the window. The root's size inside the window, not the window's.
---@field height? Length|Bound `[0, 8192]`, default: fill the window. As `width`.
---@field inhibit_shortcuts? boolean|Bound Default `false`. While this surface has the keyboard, asks the compositor for the keys it binds as shortcuts, so a keybind recorder hears them in `on_key`. Give it a cancel button and a timeout: the user's own shortcuts stop working. The compositor may refuse, and the config cannot tell.
---@field on_escape? fun() Escape pressed while this surface or a popup under it has the keyboard and no focused field took it: a field with text to clear or an `on_cancel` keeps its own Escape. Once per press; the innermost shown popup declaring it wins, with no order promised among sibling popups. Never on a surface without `keyboard_interactivity`.
---@field reset_on_close? (StateSignal<any>|ScrollSignal)[] Default `{}`. `state` and `scroll` handles written back when this surface stops being shown: `visible` turning false, a reload removing it, its last output leaving, or its parent closing (a popup). A state returns to its declared `initial`, running its `on_change`; a scroll to the top. Anything else in the list fails the evaluation (ADR-0289).
---@field child? Node|Bound The one root node; a function `child` is refused.

---@alias PopupAnimations { accessible_name?: Animation, anchor?: Animation, anchor_rect?: Animation, autofocus?: Animation, background?: Animation, blend?: Animation, border_color?: Animation, border_dash?: Animation, border_dash_offset?: Animation, border_width?: Animation, child?: Animation, clip?: Animation, compositor_blur?: Animation, constraint_adjustment?: Animation, corner_shape?: Animation, corner_smoothing?: Animation, cursor?: Animation, drop_hover?: Animation, effect?: Animation, focus_ring?: Animation, focus_target?: Animation, focus_visible?: Animation, focused?: Animation, geometry?: Animation, grab?: Animation, gravity?: Animation, height?: Animation, hittable?: Animation, hover?: Animation, id?: Animation, mask?: Animation, max_height?: Animation, max_width?: Animation, min_height?: Animation, min_width?: Animation, offset?: Animation, on_click?: Animation, on_dismiss?: Animation, on_double_click?: Animation, on_drag?: Animation, on_drag_out?: Animation, on_drop?: Animation, on_escape?: Animation, on_hover?: Animation, on_key?: Animation, on_key_release?: Animation, on_press?: Animation, on_wheel?: Animation, on_wheel_x?: Animation, opacity?: Animation, origin?: Animation, padding?: Animation, parent?: Animation, pointer?: Animation, radius?: Animation, reset_on_close?: Animation, ring?: Animation, rotate?: Animation, scale?: Animation, settled?: Animation, shadow_mode?: Animation, shadows?: Animation, shape?: Animation, submits_secure?: Animation, translate?: Animation, visible?: Animation, width?: Animation, exit?: Exit, move?: MoveAnimation, [string]: "no such property" }
---@class PopupProps: NodeBase, BoxBase
---@field animate? PopupAnimations|Bound Tween named properties to each newly resolved value without running Lua (ADR-0145). `move` eases a matched node to its new parent-relative layout position; an ancestor that shifts needs its own `move`. `exit` runs after removal. Only a node already on screen animates, unless an entry has `from`.
---@field id string Required. The surface's identity across reloads, unique among surfaces. A `panel`'s or `lock`'s per-output instances are `"{id}@{output}"`; `output = "active"` keeps the bare `id`.
---@field parent string Required. The `id` of a shown `panel`, `window` or `popup`; hiding the parent closes this popup. On a per-output panel it opens on the clicked instance, else the first. A change applies at the next open; a `lock` cannot be a parent.
---@field anchor_rect { x?: number, y?: number, width: number, height: number, [string]: "no such property" }|Bound Required. In the parent's surface coordinates; `width`/`height` in `(0, 8192]`, `x`/`y` default `0`. Usually the rect `on_click` passes.
---@field anchor? PopupAnchor|Bound Default `"center"`. The point on `anchor_rect` the popup hangs from.
---@field gravity? PopupAnchor|Bound Default `"center"`. The direction it extends from that point: `"bottom"` hangs it below, `"bottom_right"` below and to the right.
---@field constraint_adjustment? ("slide_x"|"slide_y"|"flip_x"|"flip_y"|"resize_x"|"resize_y")[]|Bound Default `{ "flip_y", "slide_x" }`. How the compositor may keep it on screen; `{}` for none, order is ignored.
---@field offset? { x?: number, y?: number, [string]: "no such property" }|Bound Default `{ x = 0, y = 0 }`. Pixel nudge after `anchor` and `gravity`; an absent axis is `0`, negative moves up or left.
---@field width? number|Bound Default: content. Pixels in `(0, 8192]`; no `"fill"` or `%`. Omitted sizes to the content, bounded by the parent panel's output (the first output if unknown) and the root's `max_width`/`max_height`; an open popup follows it through `xdg_popup.reposition` (xdg-shell v3+).
---@field height? number|Bound Default: content. As `width`; each axis is independent.
---@field grab? boolean|Bound Default `true`. Takes an input grab so an outside click dismisses it; it needs a click to grab from, and a denied grab dismisses the popup. `false` for a hover tooltip.
---@field on_dismiss? fun() Closed by a click outside it (on another app or another shell surface), a denied grab, its parent going away, or the end of a drag out of a popup with a `grab`; not called when the config hides it. Set `visible = false` here, or it reopens on the next click (ADR-0051).
---@field visible? boolean|Bound Default `true`. Opens and closes the popup; state and `id` survive (ADR-0049).
---@field on_escape? fun() Escape pressed while this surface or a popup under it has the keyboard and no focused field took it: a field with text to clear or an `on_cancel` keeps its own Escape. Once per press; the innermost shown popup declaring it wins, with no order promised among sibling popups. Never on a surface without `keyboard_interactivity`.
---@field reset_on_close? (StateSignal<any>|ScrollSignal)[] Default `{}`. `state` and `scroll` handles written back when this surface stops being shown: `visible` turning false, a reload removing it, its last output leaving, or its parent closing (a popup). A state returns to its declared `initial`, running its `on_change`; a scroll to the top. Anything else in the list fails the evaluation (ADR-0289).
---@field child? Node|Bound The one root node; a function `child` is refused.

---@alias LockAnimations { accessible_name?: Animation, autofocus?: Animation, background?: Animation, blend?: Animation, border_color?: Animation, border_dash?: Animation, border_dash_offset?: Animation, border_width?: Animation, child?: Animation, clip?: Animation, compositor_blur?: Animation, corner_shape?: Animation, corner_smoothing?: Animation, cursor?: Animation, drop_hover?: Animation, effect?: Animation, focus_ring?: Animation, focus_target?: Animation, focus_visible?: Animation, focused?: Animation, geometry?: Animation, hittable?: Animation, hover?: Animation, id?: Animation, mask?: Animation, max_height?: Animation, max_width?: Animation, min_height?: Animation, min_width?: Animation, on_click?: Animation, on_double_click?: Animation, on_drag?: Animation, on_drag_out?: Animation, on_drop?: Animation, on_hover?: Animation, on_key?: Animation, on_key_release?: Animation, on_press?: Animation, on_wheel?: Animation, on_wheel_x?: Animation, opacity?: Animation, origin?: Animation, padding?: Animation, pointer?: Animation, radius?: Animation, ring?: Animation, rotate?: Animation, scale?: Animation, settled?: Animation, shadow_mode?: Animation, shadows?: Animation, shape?: Animation, submits_secure?: Animation, translate?: Animation, exit?: Exit, move?: MoveAnimation, [string]: "no such property" }
---@class LockProps: NodeBase, BoxBase
---@field animate? LockAnimations|Bound Tween named properties to each newly resolved value without running Lua (ADR-0145). `move` eases a matched node to its new parent-relative layout position; an ancestor that shifts needs its own `move`. `exit` runs after removal. Only a node already on screen animates, unless an entry has `from`.
---@field id string Required. The surface's identity across reloads, unique among surfaces. A `panel`'s or `lock`'s per-output instances are `"{id}@{output}"`; `output = "active"` keeps the bare `id`.
---@field child? Node|fun(output: string): Node?|Bound The one root node. A function runs per output instance with its connector name (ADR-0121); `nil` leaves that instance empty.
---@field width? nil Refused: the lock covers each output (ADR-0052).
---@field height? nil Refused, as `width`.
---@field visible? nil Refused: the session lock decides when it shows.

---A layer surface (`zwlr_layer_surface_v1`): bar, dock, wallpaper, OSD, launcher.
---[docs](https://anasgets111.github.io/mantle/surfaces/panel.html)
---@param props PanelProps
---@return Surface
function panel(props) end

---An `xdg_toplevel`: settings window, dialog.
---[docs](https://anasgets111.github.io/mantle/surfaces/window.html)
---@param props WindowProps
---@return Surface
function window(props) end

---An `xdg_popup` on its parent: dropdown, context menu, tooltip. No Wayland object while hidden.
---[docs](https://anasgets111.github.io/mantle/surfaces/popup.html)
---@param props PopupProps
---@return Surface
function popup(props) end

---An `ext_session_lock_surface_v1` per output, shown while the session is locked. Declaring one does not lock (ADR-0052). At most one per config.
---[docs](https://anasgets111.github.io/mantle/surfaces/lock.html)
---@param props LockProps
---@return Surface
function lock(props) end
