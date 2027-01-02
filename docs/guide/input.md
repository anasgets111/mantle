# Input

Pointer and keyboard input: clicks, drags and the wheel on any node, hover, scrolling
containers, keyboard activation, and typing into a `textfield`, including password fields whose
keys never reach Lua. A handler usually writes a [named state](signals.md#named-state), and the next
[pass](signals.md#how-re-resolution-works) shows the result.

```lua
local clicks = state("clicks", 0)

return panel {
    id = "bar",
    layer = "top",
    keyboard_interactivity = "on_demand",
    anchor = { top = true },
    child = rect {
        padding = 8,
        background = "#313244",
        accessible_name = "Increase clicks",
        on_click = function(rect, which)
            if which == "left" then clicks:set(clicks:get() + 1) end
        end,
        children = { text { content = clicks:map(function(n) return "Clicked " .. n end) } },
    },
}
```

## Hit testing

Every pointer event asks which nodes lie under the pointer, from the surface down.

| Rule | Detail |
| :--- | :--- |
| Transforms | A node is hit where it is painted, after `scale`, `rotate` and `translate` |
| Stacking | Siblings are asked topmost first: higher `z`, then later in declaration order |
| Clipping | A point outside a node that clips (`clip = "box"` or `"rounded"`, a `mask`, a scroll viewport, a surface) reaches none of its children; a child overflowing any other node is hit where it paints |
| Skipped | `visible = false` subtrees and nodes playing an [exit](animation.md#exit). `opacity = 0` is still hit |
| Pass-through | `hittable = false` skips a node and its descendants, so a decorative overlay does not swallow the click meant for what is under it. A descendant with `hittable = true` is hit again, and the skipped ancestor's handlers, cursor and hover apply when it is. Hover, cursor, wheel and the surface input region skip it too |
| Edges | Half-open: two nodes sharing an edge never both take it |
| Rects | Every `rect` argument and `hover_rect` value is the node's surface-local `{ x, y, width, height }` laid-out box, before transforms |

## Pointer

Any node takes clicks, drags and the wheel, hit-tested by its own box. For each event the innermost
node with a handler for that event wins; a node without one is transparent, so a handle inside a
draggable track leaves the track draggable, and a `text` with no handler passes the click to the
`row` around it. A node with a handler or `submits_secure = true` shows the `"pointer"` cursor unless it
sets its own [`cursor`](../nodes/index.md#cursor-names).

| Handler | Arguments | Contract |
| :--- | :--- | :--- |
| `on_click(rect, button, pointer, modifiers)` | `button` is `"left"`, `"right"`, `"middle"`, `"back"` or `"forward"`; `pointer` is `{ x, y }` in the node's own untransformed box (mapped back through its transforms and its ancestors'), unclamped | Fires on release over the same node that was pressed, with the same mouse button. Other mouse buttons are ignored. On a `textfield` only non-left buttons fire, and only the field's own `on_click`, never an ancestor's; a left press edits the field and a `secure_submit` field fires none. The press focuses the field and keeps a selection it lands in, so `:cut()` and `:copy()` act on it |
| `on_double_click(rect, button, pointer, modifiers)` | As `on_click` | Fires after `on_click` on the release completing a second click on the same node with the same button, within 400 ms and 4 px of the first click's release. See below |
| `on_press(rect, button, pointer, modifiers)` | As `on_click` | Fires at press, for any of those buttons, before the release and so before `on_click`. A `textfield` calls only its own, for non-left buttons. See below |
| `on_drag(rect, pointer, phase, modifiers, velocity)` | `pointer` is `{ x, y }` in the node's own untransformed box (mapped back through its transforms and its ancestors'), unclamped; `phase` is `"start"`, `"move"` or `"end"`; `velocity` is `{ x, y }` in surface px per second | Left button only. See below |
| `on_drag_out()` | None | A left press that moved more than 8 px. Returns what to drag into another app. See [dragging out](#dragging-out) |
| `on_wheel(rect, steps, modifiers, scroll)` | `steps` is a number of wheel notches; `scroll` is `{ source, inverted }` | Vertical wheel only. See below |
| `on_wheel_x(rect, steps, modifiers, scroll)` | As `on_wheel` | Horizontal scrolling only: two fingers on a touchpad, or a wheel that tilts |
| `submits_secure = true` | — | Sends the armed [secure field](#secure-fields) on click, like Enter; works without `on_click` and runs before it |

**Click.** A press arms the click and the release fires it. Leaving the node and coming back
before release still clicks; the pointer leaving the surface cancels. The click also cancels if the
node's laid-out box moved between press and release, so give press feedback with `scale` or
`translate` rather than `width` or `margin`. A `textfield` clicks only as the `on_click` row says. A link in a `text` (`on_link`) takes
the click before any `on_click`, the text's own included.

**Double click.** `on_click` fires for both clicks, then `on_double_click` for the second; a third
click starts a new pair, so a triple click is one double and one single. The innermost node with
`on_double_click` takes it, apart from `on_click`'s target: an icon with only `on_double_click`
inside a row with `on_click` still lets each single click reach the row. The pair is the same node
even if the first click moved or resized it. A left click on a `textfield` goes to the field and
never doubles; its non-left clicks double on its own handler. Enter, Space and
screen-reader activation never double-click, and a node with only `on_double_click` takes no
keyboard focus. Wayland has no portable double-click setting, so the 400 ms and 4 px are fixed.

**Modifiers.** Each pointer handler but `on_drag_out` takes `modifiers` after its own arguments (only `on_drag`'s `velocity` and a wheel's `scroll` follow it), the `{ ctrl, shift, alt, super }` booleans
`on_key` reports, so a list can toggle on Ctrl-click or extend on Shift-click. Enter and Space
activation report the keyboard's modifiers too. Wayland tells a client the modifiers only while one
of its surfaces has keyboard focus; otherwise all four read `false`.

```lua
local picked = state("picked", false)
return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true },
    keyboard_interactivity = "on_demand", -- modifiers need keyboard focus
    child = rect {
        padding = 8,
        background = picked:map(function(on) return on and "#89b4fa" or "#313244" end),
        on_click = function(_, _, _, modifiers)
            picked:set(modifiers.ctrl and not picked:get() or not modifiers.ctrl)
        end,
        children = { text { content = "Ctrl-click toggles" } },
    },
}
```

**Press.** `on_press` is the one place a callback can start a window move, resize or menu with
[`toplevel(id)`](../surfaces/window.md#custom-title-bar): the compositor checks those requests
against the press, and `on_click` fires on release, too late. An `on_drag` `"start"` works too.
After the compositor takes the pointer it may send no release, so the engine ends the drag and the
armed click there: a running `on_drag` gets its `"end"` at once and `on_click` does not fire.

**Drag.** A left press on an `on_drag` node calls `"start"` at once, so clicking a slider track
also seeks. Pointer motion on that surface then calls `"move"`, wherever the pointer is. A fast
mouse can move several times before the shell lays out again; those arrive as one `"move"` at the
newest position, so a handler may add up how far `pointer` moved. `velocity` still counts each of
them. Motion is never merged across a press, release, wheel or key, and `"end"` has its own position.
To draw a freehand line, join the points: a quick stroke can skip some.
`"end"` comes on the left release, when the pointer leaves the surface, or when the surface closes.
`rect` is the node's current box and `pointer` is measured against it, so a node that moves mid-drag
shifts both. A node hidden or removed mid-drag keeps reporting against the last box it had. On
release, `"end"` fires first and the click (if the node also has `on_click`) after it; a leave ends
the drag and cancels the click.

`velocity` is how fast the pointer moved over the last 100 ms, in surface logical px per second,
timed by the compositor's event clock rather than when the shell got round to the event. It is
`{ x = 0, y = 0 }` on `"start"`, and on `"end"` when the pointer was still for 100 ms before the
release. Motion spanning under 8 ms keeps the last measured value, so a 1 px twitch after a rest
does not read as a flick. A drag that ends without a release (the pointer leaving the surface, the
surface closing, a compositor move) reports the last motion's velocity, so a flick off the edge
keeps its speed. The velocity on `"end"` is what a flick scroll keeps going with. `mantle input
drag` reports zero.

**Touch.** A finger on a touchscreen is the left button, with nothing to turn on in Lua:

| Finger | Does |
| :--- | :--- |
| Tap | A left click. Two within 400 ms and 8 px are a double click |
| Still for 500 ms, then up | A right click: `on_press("right")`, then `on_click("right")`. `on_press("left")` and `on_drag` `"start"` and `"end"` come first. A left click instead if that `on_press` opened a popup with a `grab` |
| Moves 8 px along a [scroll container](#scroll) that has room to scroll | Scrolls it, and coasts once up. Nothing is pressed. The innermost one on the finger's axis wins. A finger on a coasting container stops and holds it |
| Moves 8 px any other way | Drags, for `on_drag`, `on_drag_out` and text selection. Lifting never clicks, even back on the node |
| Still for 500 ms over a scroll container, then moves | Drags, along its axis too. A vertical slider in a scrolling `column` needs this |

Over a scroll container that can scroll, `on_press` and `on_drag` wait until the finger lifts, drags
or has been still for 500 ms. One finger acts at a time, and others do nothing until it lifts. A drag
that ends without a lift gets `"end"` at zero velocity and nothing clicks: when the compositor takes
the finger for a gesture or a drag out, the touchscreen is unplugged, the surface closes, the session
locks, or a mouse button or `mantle input` presses.

Hyprland does not say that it took a finger, so there the drag stays held until the next press or
touch. A touch by another finger counts once the first has not moved for a second, so a second finger
can end a drag that rests that long.

A finger never hovers: `hover`, `on_hover`, `pointer(name)`, `on_wheel`, `on_wheel_x` and `cursor` do
not see it, so give anything shown on hover a click too.

Limits of the compositors: on niri a tap outside the shell does not close a popup with a `grab`; a tap
on one of the shell's own surfaces does. sway 1.12 cannot drop what a finger drags to another app: an
`on_drag_out` there ends as `"cancelled"` at the next touch, and that touch does nothing else. Hyprland
drops what a finger drags when any finger lifts.

**Wheel.** `steps` is positive when scrolling up and negative when scrolling down. One notch is
`1`; high-resolution wheels send fractions of a notch, and touchpads send distance divided by one
notch's 39 px. Horizontal motion goes to `on_wheel_x` instead, positive to the left, and never
reaches `on_wheel`; only a horizontal scroll container competes for it. A diagonal swipe is split:
`on_wheel_x` hears its horizontal part, and the innermost `on_wheel` node or
[scroll container](#scroll) under the pointer takes the rest, with no chaining to a parent. On a node
that is both, the scroll wins.

**Natural scrolling.** It reverses `steps`: two fingers moving up scroll down. That suits content, but
a volume or brightness level should follow the hand, so negate `steps` when `scroll.inverted` is
`true`, as the example below does. `scroll.source` is `"wheel"`, `"finger"` (a touchpad) or
`"continuous"` (such as a trackpoint). Each is `nil` when the compositor did not send it, and always
under [`mantle input`](cli.md#injecting-input); treat a `nil` `inverted` as `false`. A seat added after
the shell started never reports `inverted`.

Hyprland 0.57.2 always reports `inverted = false`. There, add a setting of your own for a touchpad with
natural scrolling:

```lua
local natural_touchpad = true -- the same as input:touchpad:natural_scroll in Hyprland

local function by_hand(steps, scroll)
    local inverted = scroll.inverted or (natural_touchpad and scroll.source == "finger")
    return inverted and -steps or steps
end
```

<!-- shot-alt: A brightness card with a sun icon, a yellow slider filled to half its track, and the percentage. -->
```lua,shot
local level = state("brightness", 0.5)
local function clamp(value) return math.max(0, math.min(1, value)) end
local percent = level:map(function(value) return string.format("%d%%", math.floor(value * 100 + 0.5)) end)

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true },
    child = row {
        padding = 14,
        spacing = 12,
        radius = 12,
        background = "#1e1e2e",
        children = {
            icon { name = "display-brightness-symbolic", size = 18, foreground = "#f9e2af", align_v = "center" },
            rect {
                width = 200,
                height = 10,
                radius = 5,
                align_v = "center",
                clip = "rounded",
                background = "#45475a",
                -- A press is "start", so clicking the track also seeks.
                on_drag = function(rect, pointer, phase) level:set(clamp(pointer.x / rect.width)) end,
                on_wheel = function(_, steps, _, scroll)
                    if scroll.inverted then steps = -steps end -- follow the hand under natural scrolling
                    level:set(clamp(level:get() + steps * 0.05))
                end,
                children = { rect { height = "fill", background = "#f9e2af", width = percent } },
            },
            text { content = percent, width = 36, foreground = "#cdd6f4", align_v = "center" },
        },
    },
}
```

## Hover

`hover(name)` returns a read-only boolean signal, `false` until the pointer first arrives. Bind it
to a node's `hover` and the engine writes it as the pointer moves; read the same signal anywhere
else to react. The name is the identity: every `hover("wifi")` call returns the same signal, and it
survives reloads. A name that no node binds and no Lua value holds may be dropped, which resets its
`hover_rect`: removing the node, rather than hiding it, can start the next `hover("wifi")` fresh.

| API | Contract |
| :--- | :--- |
| `hover = hover(name)` | Any node kind. `true` while the pointer is over the node or any of its children (hit-tested, so clipping and stacking apply). Removing the node or its `hover` property clears the signal. Pointer leaving the surface, or the surface closing, turns every hover off. When layout moves nodes under a still pointer, hover follows. Nodes of one surface that share a name are one region: `true` while the pointer is over any of them |
| `on_hover(inside)` | Called with `true`/`false` on each crossing caused by the pointer. Nodes that share a hover name get one call as the pointer enters or leaves the region, on the node entered or left, or on another of them if that one has no `on_hover`. Moving between them calls nothing, so give each row of a list its own name. Layout moving a node under or off a still pointer updates `hover` but does not call it; the next pointer motion does. If a hovered node is removed, including by a reload, its last handler receives `false` on the next pointer event or surface teardown. Refused unless the same node has `hover` |
| `hover_rect(name)` | Read-only signal of the node's rect from the last time its hover turned on; moving straight to another node of the same name keeps it. It keeps that rect after the pointer leaves, reads `{ x = 0, y = 0, width = 1, height = 1 }` before the first hover, and is updated before `on_hover` runs. Use it as a tooltip `popup`'s `anchor_rect` |
| `cursor` | The pointer shape over a node: one of the [cursor names](../nodes/index.md#cursor-names), defaults in [common properties](../nodes/index.md#common-properties). The innermost node that sets one wins, and an explicit one beats a kind's default |

```lua
local over = hover("wifi")

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true },
    child = rect {
        padding = 6,
        radius = 6,
        hover = over,
        background = over:map(function(on) return on and "#45475a" or "#313244" end),
        on_hover = function(inside) log.debug("wifi hovered:", inside) end,
        on_click = function() process.detach("nm-connection-editor", {}) end,
        children = { icon { name = "network-wireless-symbolic", size = 16 } },
    },
}
```

## Pointer position

`pointer(name)` returns a read-only signal of the pointer's `{ x, y }` in logical pixels from the
top-left corner of one node, or `nil` while the pointer is outside it. Bind it to a node's `pointer`;
the name is the identity, as for `hover`.

| API | Contract |
| :--- | :--- |
| `pointer = pointer(name)` | Any node kind. A table while the pointer is over the node or any of its children (the same rule as `hover`), `nil` otherwise, including after it leaves the surface. Coordinates are in the node's own untransformed space and unclamped, like `on_click`'s `pointer`. Updated once per motion batch and when layout moves the node under a still pointer |
| Cost | Motion writes it only while something reads it. A signal nothing reads costs the hit walk the pointer already does; a read one re-resolves only the instances that read it. One output's instance holds the position while the pointer is on it, as the name is one signal across outputs |

A `pointer` read only inside a callback (`on_click`, `on_press`, `on_key`) is always `nil`: nothing
read it, so motion never wrote it. Bind it to a node's `pointer`, or read it in a computed that a node
reads.

```lua
local at = pointer("canvas")

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true },
    child = rect {
        width = 200,
        height = 60,
        pointer = at,
        children = {
            rect {
                width = 8,
                height = 8,
                radius = 4,
                background = "#f5c2e7",
                visible = at:map(function(p) return p ~= nil end),
                translate = at:map(function(p) return { x = p and p.x - 4 or 0, y = p and p.y - 4 or 0 } end),
            },
        },
    },
}
```

## Drag and drop

A shell surface takes files, links and text dragged from another app, such as a file manager or a
browser. Hyprland and niri deliver drags to layer-shell panels. The other direction is
[dragging out](#dragging-out).

| API | Contract |
| :--- | :--- |
| `on_drop(drop)` | Any node kind. The node accepts a drag while it is under the pointer; nowhere else does. Called once the dropped data is read: `drop.files` lists local files as absolute paths, `drop.uris` every URI as sent (`file://` and links such as `https://`), `drop.text` dropped plain text. `drop.rect` and `drop.pointer` are as in `on_click`, at the release. Not called for a payload over 64 KiB or 256 URIs, one not read within 3 s, or a node gone by then |
| `drop_hover = drop_hover(name)` | Any node kind. `true` while a drag carrying files or text is over the node or its children, hit-tested like `hover`, whether or not a node there takes the drop. Use it to highlight a drop target, or to act on a button a drag rests over. The pointer does not move `hover` during a drag, so `hover` cannot do this |
| Order | The innermost `on_drop` node under the pointer takes the drop. A drag that carries neither `text/uri-list` nor plain text sets no `drop_hover` and is never accepted. A `lock` surface takes no drops |

Drags reach only a surface's [input region](../surfaces/index.md#input-region). An `on_drop` node
claims its box, painted or not, so an unpainted one also blocks clicks to the windows beneath it;
a node with only `drop_hover` and nothing painted claims nothing and sees no drag. `drop.text` is
the sender's text as is, control characters included, and a decoded path may contain a newline:
pass paths as separate arguments, never through a shell string. On Hyprland the first `drop_hover`
answer can come from the surface's centre until the pointer moves.

```lua
local over = drop_hover("inbox")

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true },
    child = rect {
        padding = 8,
        radius = 6,
        drop_hover = over,
        background = over:map(function(on) return on and "#45475a" or "#313244" end),
        on_drop = function(drop)
            for _, path in ipairs(drop.files) do log.info("dropped", path) end
        end,
        children = { text { content = "Drop files here" } },
    },
}
```

### Dragging out

`on_drag_out` on any node drags files, links or text into another app, or onto an `on_drop` node of
this shell. It is called once, when a left press on the node has moved more than 8 px, and returns
what to offer. Released sooner, the press is a click.

| Field | Contract |
| :--- | :--- |
| `files` | Absolute paths, sent as `file://` URIs. Any path your user can name; whether it exists is not checked |
| `uris` | Links such as `https://`, sent after the files. Each needs a scheme and no spaces |
| `text` | Plain text. Next to `files` it is what a terminal or an editor without file drops takes |
| `on_end(result)` | Runs once: `"dropped"` when the receiver finished, else `"cancelled"`. Runs even if the node is gone or the config reloaded, but not after a Renderer crash |

| Rule | Detail |
| :--- | :--- |
| Picture | The node, as it looks when the drag starts and cut to its box, follows the pointer. It is drawn at its laid-out size and upright: `scale`, `rotate`, `translate` and a running `move` do not apply |
| No drag | Return `nil`. `on_drag` and `on_click` go on, and `on_drag_out` is not asked again for this press |
| Click and `on_drag` | Once the drag starts, the click is off and a held `on_drag` gets its `"end"` |
| Limits | 64 KiB of text, 64 KiB and 256 entries of files and links together. Anything over, a relative path or an unknown key starts no drag and logs why; nothing is cut |
| Copy only | The receiver is offered a copy, never a move, so it has no reason to delete your file |
| Popup | A drag out of a popup with a `grab` closes that popup when it ends, through `on_dismiss` |
| Session lock | Asking for the lock ends a running drag as `"cancelled"`, even if the compositor then refuses it, and no drag starts until the lock is gone |
| Not offered | On a `lock` surface, on a `textfield`, and by `mantle input`, whose press the compositor does not know |

`"dropped"` is the receiver's word, not proof that it kept the data. On Hyprland it also comes from an
app that let go of the drop without finishing it. A receiver that never answers is given 10 s after
the drop, then the drag ends as `"cancelled"`. Hyprland does not announce the drop, so there such a
drag has no time limit, and the pointer stays in it until the app answers or exits.
A Flatpak app gets the path, but may lack the permission to open it.

```lua
local shot = "/tmp/shot.png"
local kept = state("kept", true)

return panel {
    id = "shelf",
    layer = "top",
    anchor = { top = true },
    child = rect {
        visible = kept,
        padding = 8,
        background = "#313244",
        on_click = function() process.detach("xdg-open", { shot }) end,
        on_drag_out = function()
            return { files = { shot }, text = shot, on_end = function(result) kept:set(result ~= "dropped") end }
        end,
        children = { text { content = shot } },
    },
}
```

## Scroll

`scroll(name)` returns a read-only signal holding a scroll offset in px, `0` at first. Bind it to
the `scroll` property of a `row`, `column` or `list` and the wheel moves that container's children.
Like `hover`, the name is the identity and survives reloads, and a name nothing holds may be dropped,
which resets the offset to `0`. For a reset you can rely on, list it in
[`reset_on_close`](../surfaces/index.md#reset-on-close).

| Rule | Detail |
| :--- | :--- |
| Axis | A `column` or vertical `list` scrolls with the vertical wheel, a `row` or horizontal `list` with the horizontal one only |
| Distance | One wheel notch is 39 px; a touchpad scrolls the distance it reports |
| Bound | The offset stays within `[0, content − viewport]`: the wheel stops at the ends the last layout measured, and layout clamps again and writes the clamped value back. A `map` of it that read an offset layout then moved (content that shrank, or a `:reveal` or `:scroll_to`) lays out again before the frame is drawn. The container needs a bounded size on its axis (fixed, `"fill"` or `max_*`); one sized by its content has nothing to scroll |
| Cost | While only `scroll` properties read the signal, the wheel moves the laid-out children without a layout pass. A `map` or `:get()` of it, or a `scroll` inside a `list` item, costs a pass per wheel event, or per frame while an eased notch runs |
| Inertia | Fingers lifting from a touchpad or touchscreen coast to a stop in 0.75 s; no `animate` needed. Wheel notches don't |
| Smooth | `animate = { scroll = 160 }` on the container eases each wheel notch: notches add to a target that stops at the ends, and the offset follows it frame by frame. The signal holds the offset on screen, so a `map` of it lays out each frame from what that frame draws. `:reveal`, `:scroll_to` and `:scroll_by` ease too; a touchpad, a high-resolution wheel and `reset_on_close` move it at once. See [animation](animation.md#scroll) |
| `:reveal(index)` | On the next pass, scrolls the least distance that shows the `index`-th visible child (1-based; a `list`'s items in source order). An index past the end does nothing; below 1 raises. Only a `scroll` signal has it |
| `:scroll_to(offset)` | On the next pass, moves to `offset` px, clamped to the bound. NaN and infinity raise. Only a `scroll` signal has it |
| `:scroll_by(delta)` | Like `:scroll_to`, but adds `delta` to where the offset is headed, as a wheel notch does: during an eased run the signal reads the offset on screen, so `:scroll_to(s:get() + step)` would fall short, while clicks of `:scroll_by(step)` add up. A request waits for its container to be shown, and sums with an earlier one in the same turn before clamping (`:scroll_to(900)` then `:scroll_by(-50)` asks for 850). `reset_on_close` drops it, and so does the next pass when no container in any surface holds the signal (a hidden one still does), so an area built later starts at the top; a request made in the same turn as the area it scrolls lands. A container that is leaving (playing its [exit](animation.md#exit)) does not hold it |

Arrow buttons for a carousel; `strip:scroll_to(0)` would rewind it:

```lua
local strip = scroll("carousel")
local cards = {}
for i = 1, 12 do cards[i] = rect { width = 120, height = 80, radius = 8, background = "#313244" } end
local function arrow(label, step)
    return rect {
        padding = 6,
        accessible_name = label,
        on_click = function() strip:scroll_by(step) end,
        children = { text { content = label } },
    }
end

return panel {
    id = "carousel",
    layer = "top",
    child = row { spacing = 8, children = {
        arrow("<", -128),
        row { width = 376, spacing = 8, scroll = strip, animate = { scroll = 200 }, children = cards },
        arrow(">", 128),
    } },
}
```

## Keyboard controls and accessibility

A node with `on_click`, `submits_secure = true`, `on_key` or `on_key_release` becomes a keyboard control when it has a nonempty
`accessible_name`. The name is announced through AT-SPI. Give every `textfield` an
`accessible_name` too; fields take focus through their existing callbacks or `secure_submit`.
Keys reach controls only on the surface with keyboard focus. Panels use
`keyboard_interactivity = "on_demand"` or `"exclusive"`; shown popups under that surface share its
focus scope.

Tab moves to the next control in document order across the focused surface and its shown popups.
Shift+Tab moves backward, and both wrap. With Ctrl, Alt or Super held, Tab moves nothing and reaches `on_key`. Hidden, leaving and zero-size controls are skipped.
Tab on the only control, while it holds focus, moves nothing, shows the outline and reaches `on_key`.
Enter or Space activates a named control once per press, calling `on_click(rect, "left", pointer)`
with `pointer` at the node's centre, and running `submits_secure` when set. Pointer presses also focus
named controls.

A `panel`, `window` or `popup` takes `on_escape()` for dismissing without a field. It fires once per
Escape press (not on repeat) on the innermost shown popup under the focused surface that declares
it (no order is promised among sibling popups), else the surface itself, and never on a surface
without keyboard focus. A focused field keeps its own Escape while it has text to clear (or a
composition) or declares `on_cancel`; otherwise Escape reaches `on_escape`, so a launcher can clear
on the first Escape and close on the second.

```lua
local open = state("menu_open", true)

return panel {
    id = "menu",
    layer = "overlay",
    anchor = { top = true },
    keyboard_interactivity = "on_demand",
    visible = open,
    on_escape = function() open:set(false) end,
    child = text { content = "Menu" },
}
```

### Key handlers

`on_key(key)` on any node or surface hears the keys of a custom control: a grid, a menu, a slider.
`key` is `{ name, text, modifiers = { ctrl, shift, alt, super }, repeat }`.

| Field | Meaning |
| :--- | :--- |
| `name` | The xkb keysym name for the key under the active layout: `"a"` (`"A"` with Shift), `"Return"`, `"Escape"`, `"space"`, `"Down"`, `"Page_Down"`, `"F5"`, `"KP_Enter"`. `on_key` names are case-sensitive. `mantle input key` takes the same names in any case |
| `text` | What the key types, `nil` when it types nothing: Return, arrows, F-keys and every chord with Ctrl, Alt or Super (AltGr still types) |
| `modifiers` | Which of Ctrl, Shift, Alt and Super are held. `mantle input key` sets Ctrl and Shift only |
| `repeat` | `true` for an auto-repeat while the key is held, `false` for the press |

A key goes to the focused node first, then each ancestor up to the surface, which hears it last
whether or not it holds a control. A handler that returns `true` stops it; returning nothing or
`false` passes it up. A node without `on_key` is skipped. Without focus on a control, only the
surface's own `on_key` hears keys, while the surface has the keyboard. A control's `on_key` runs
before its Enter/Space activation, and a handled Escape never reaches `on_escape`.

A node with `on_key` takes Tab focus, a press and the outline like any named control, but only with an
`accessible_name`, so a screen reader can announce it. Without one it is not focusable, and hears just
what its descendants pass up. That is how a container sees the keys of the field inside it.

A focused plain `textfield` takes the keys it edits with (characters, Backspace, Delete, Enter, caret
motion, Ctrl+A/Z/Y, and Escape, unless `escape = "pass"` or there is nothing to clear and no `on_cancel`) and passes the rest up:
Up, Down, paging, Tab when the field is the only control, an arrow at the caret's edge, F-keys and other
Ctrl chords (Ctrl+C, Ctrl+X and Ctrl+V copy, cut and paste while a field takes them, and reach `on_key` otherwise), and any character key held
with Alt or Super (AltGr still types). Tab moves control focus when it can, so
`on_key` hears a plain Tab only where nothing moves. Repeats arrive with `repeat = true`.

A key typed into a `secure_submit` field never reaches `on_key`, and while one is armed no `on_key` on
that surface is called.

`on_key_release(key)` hears a key going up, routed the same way: focused node first, then each
ancestor, then the surface; `true` stops it. `key` is the press's `name` and `text` with the
modifiers held at release, and no `repeat`. A release is heard only when its press was offered to
`on_key`, whether or not a handler took it, and goes to the node that press was routed from even
if the press moved focus: never for a key a field typed or pasted with, a Tab that moved focus, a
key typed into an armed `secure_submit` field, a bare modifier, a key already held when the
keyboard entered, or after the keyboard left. Like `on_key`, it makes a node focusable only with
an `accessible_name`. `mantle input key` sends the release right after the press.

```lua
local picked = state("picked", 1)

return panel {
    id = "grid",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = row {
        accessible_name = "Picker",
        on_key = function(key)
            if key.name == "Right" and not key.modifiers.ctrl then
                picked:set(picked:get() + 1)
                return true
            elseif key.name == "Left" then
                picked:set(math.max(1, picked:get() - 1))
                return true
            end
        end,
        children = { text { content = picked:map(tostring) } },
    },
}
```

The engine draws a black and white outline around the focused control only when Tab, Shift+Tab or
an assistive-technology action moved focus there. Focus from a press, `autofocus` or
`focus_target(name):request()` from a press, click or drop draws none, and a press hides an outline Tab drew. `focus_ring = false`
keeps the outline off a node. The outline follows the node's `radius`, `corner_smoothing` and `shape`.

`focused(name)` returns a read-only boolean signal, `false` until the bound node first holds focus.
Bind it to a node's `focused` and the engine sets it `true` while that node or any node inside it
holds control focus, however focus got there. Like `hover(name)`, the name is the identity and
survives reloads. It is not `focus_target(name)`, the handle `:request()` uses to move focus.

`focus_visible(name)` is the same signal under the rule the engine's outline follows (CSS
`:focus-visible`): `true` only while the bound node or one inside it holds control focus that Tab,
Shift+Tab, an assistive-technology action or a `:request()` from a key callback or an Enter or Space
activation moved there, and `false` after a press, `autofocus` or a `:request()` from a press, click or drop, while `focused(name)` stays `true`. It ignores `focus_ring`. Bind it to
a node's `focus_visible`, and draw a ring that shows for keyboard users only:

```lua
local search = focused("search")

return panel {
    id = "launcher",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = rect {
        padding = 6,
        radius = 8,
        border_width = 2,
        focused = search,
        border_color = search:map(function(on) return on and "#89b4fa" or "#45475a" end),
        children = {
            textfield {
                width = 240,
                height = 28,
                autofocus = true,
                focus_ring = false,
                accessible_name = "Search",
                on_change = function(text) end,
            },
        },
    },
}
```

```lua
local ring = focus_visible("save")

return panel {
    id = "dialog",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = rect {
        padding = 4,
        radius = 8,
        border_width = 2,
        focus_visible = ring,
        border_color = ring:map(function(on) return on and "#89b4fa" or "#00000000" end),
        children = {
            rect {
                padding = 6,
                background = "#45475a",
                accessible_name = "Save",
                focus_ring = false,
                on_click = function() end,
                children = { text { content = "Save" } },
            },
        },
    },
}
```

Mantle publishes the resolved node tree through AT-SPI. Text nodes expose their displayed text;
plain fields expose their draft. Secure fields expose a password role but no value or length.
Assistive-technology focus and click actions use the same control path as keyboard input. A
screen reader can also click a button on a surface without keyboard focus; the keyboard stays
where it is.

### Compositor shortcuts

The compositor keeps the keys it binds, so a keybind recorder never hears a shortcut already in use.
`inhibit_shortcuts = true` on a [`panel`](../surfaces/panel.md) or [`window`](../surfaces/window.md)
asks for those keys while that surface has the keyboard. They then reach `on_key` like any other key.
A launcher or dialog does not need it: `keyboard_interactivity = "exclusive"` is enough. It does nothing on a
compositor without `zwp_keyboard_shortcuts_inhibit_manager_v1`.

```lua
local recording = state("recording", false)
local combo = state("combo", "None")
local timeout

local function stop() recording:set(false) end

local function limit()
    if timeout then timeout:cancel() end
    timeout = timer(10000, stop)
end
if recording:get() then limit() end -- a reload cleared the timer

local function button(label, on_click)
    return rect { padding = 8, background = "#313244", accessible_name = label, on_click = on_click,
        children = { text { content = label } } }
end

return {
    panel { id = "settings", layer = "top", child = row { spacing = 8, children = {
        text { content = combo },
        button("Record", function() recording:set(true) limit() end),
    } } },
    panel {
        id = "recorder", layer = "overlay", visible = recording,
        keyboard_interactivity = "exclusive",
        inhibit_shortcuts = true,
        on_key = function(key)
            if key.name == "Escape" then return end
            local parts = {}
            for _, name in ipairs({ "super", "ctrl", "alt", "shift" }) do
                if key.modifiers[name] then parts[#parts + 1] = name end
            end
            parts[#parts + 1] = key.name
            combo:set(table.concat(parts, "+"))
            stop()
            return true
        end,
        on_escape = stop,
        child = row { spacing = 8, children = { text { content = "Press a shortcut" }, button("Cancel", stop) } },
    },
}
```

**Always give a way out that needs no key**, like the button and the timeout here. While an `"exclusive"`
panel inhibits shortcuts, a config that ignores Escape locks the user out of every other window. The
engine adds no escape of its own; the compositor has one, except mango:

| Compositor | Escape | Bound by default |
| :--- | :--- | :--- |
| Hyprland | A bind with `dont_inhibit`: `hl.bind("SUPER + Escape", hl.dsp.exec_cmd("mantle set recording false"), { dont_inhibit = true })` | No |
| niri | `Mod+Escape allow-inhibiting=false { toggle-keyboard-shortcuts-inhibit; }` | In the default config |
| sway | `bindsym --inhibited $mod+Escape seat - shortcuts_inhibitor toggle` | No |
| mango | **None.** Every bind stops, `chvt` included; only the config can end it. `allow_shortcuts_inhibit=0` refuses every request | |

Ctrl+Alt+F1 to F12 still switches the virtual terminal on Hyprland, niri and sway.

- A config cannot see a refusal. The compositor may ignore the request, by its own settings or the
  user's escape, and the recorder then misses bound keys. `mantle log` shows the compositor's answers at
  debug level; Hyprland answers yes even when its rules refuse.
- A compositor without `zwp_keyboard_shortcuts_inhibit_manager_v1` keeps its shortcuts, and `mantle log` warns once.
- A shown `popup` has no such property: it falls under the surface it opened from. A `lock` has none
  either, because it would stop the binds the user allowed on the lock screen, such as volume keys.

## Text fields

A `textfield` is a text input, one line unless [`multiline`](../nodes/textfield.md#multiline). The
engine holds what the user types (the *draft*); Lua sees it through callbacks, and sets it only with
`:set_text`. The field with *focus* is the one keys go to. It has no intrinsic width, so give it
`width`; `height` defaults to one line ([nodes](../nodes/textfield.md)).

A field takes the keyboard only when both hold:

| Condition | Detail |
| :--- | :--- |
| The surface has keyboard focus | A `panel` needs `keyboard_interactivity = "on_demand"` or `"exclusive"` ([keyboard focus](../surfaces/panel.md#keyboard-focus)); a popup shown under the focused surface shares its keys |
| The field can use keys | It has `secure_submit`, `on_change` or `on_submit`. A field with none of them (even with `on_cancel`) never takes focus, and a press on it acts like a press on empty space |

A press on the field focuses it and puts the caret under the pointer. `autofocus` focuses it without
a press.

| Property | Contract |
| :--- | :--- |
| `on_change(text)` | Every edit that changes the text, with the whole draft. Caret moves call nothing |
| `on_submit(text)` | Enter, with the whole draft (possibly `""`). The draft then clears and `on_change("")` follows; the field keeps focus. A held Enter does not repeat |
| `on_cancel(cleared)` | Escape. The draft clears, the field drops focus, `on_change("")` fires if there was text, then `on_cancel` gets whether text was removed. Without `on_cancel`, Escape clears and the field keeps focus |
| `on_key(key)` | The keys the field does not edit with, from its own `on_key` up ([key handlers](#key-handlers)): Up, Down, paging, Left, Right, Home and End when the caret cannot move that way, nothing is selected and Shift is up, Tab when the field is the only control, and any character key held with Alt or Super. The draft is untouched |
| `escape` | What Escape does: `"clear"` (the default) as under `on_cancel`; `"blur"` keeps the draft and drops focus, then calls `on_cancel(false)`; `"pass"` keeps the draft and focus and does not take the key, which goes up through `on_key` and then to the surface's `on_escape`. A `secure_submit` field ignores it |
| `autofocus` | `true`: take the keys, with the draft reset to `initial_text` (`""` when unset) and a call to `on_change` with it, when the surface gains keyboard focus or the field appears under it, or when its panel's `keyboard_interactivity` turns on from `"none"` and no control holds focus. The first visible such field or [focusable control](#keyboard-controls-and-accessibility) in document order wins. A field never takes over from one already typing, nor re-takes one the user just clicked away from, left for another field or left with Escape under `on_cancel`; that one waits until the surface next gains keyboard focus, its panel's `keyboard_interactivity` turns on, or it hides and shows again. One left for another field also takes the keys back, with its draft and no `on_change`, once that field is gone, disabled or left with Escape. A control arms only while no control holds focus, once per appearance or keyboard enter |
| `focus_target` | A `focus_target(name)` handle. `:request()` from an `on_press`, `on_click`, `on_double_click`, `on_drop`, `on_key`, `on_key_release`, or an edit typed or committed into the field (`on_change`, `on_submit`, `on_cancel`) focuses the first visible plain field with that name in the surface whose callback asked, after the callback's state changes appear. A panel and its popup are two surfaces: a request in one never reaches the other. A password field still shown at that point refuses the request, so hide the prompt with your own state in the same callback. It keeps that field's draft and caret and does not call `on_change`. A key callback's request shows the focus outline |
| `focus_target(name):set_text(text)` | Replaces the draft of every plain field with that `focus_target` and an `on_change` or `on_submit`, hidden ones too, from any callback, once it returns: caret at the end, undo history cleared, `on_change` not called, composition discarded. A field without focus keeps the text for when it takes the keys. Never reaches a `secure_submit` field. Control characters other than `\n`, or over 64 KiB, raise; a single-line field refuses a `\n` with a warning |
| `focus_target(name):cut()`, `:copy()`, `:paste()`, `:select_all()` | The chords' actions, on the plain field with that `focus_target` that holds the keyboard now; any other field, and any `secure_submit`, is left alone. They count only inside the callbacks `:request()` works from. Cut and copy also need a real key press or pointer press or click behind the callback, since the compositor wants that event's serial for the clipboard; key repeat and `mantle input key` cannot cut or copy. They apply when the callback returns. A press moves keyboard focus off the field, so call `:request()` first in the same callback |
| `initial_text` | Seeds the draft once, when the field enters the tree (a new node: a changed `id` or `key` counts as new, and a field that leaves and returns is seeded again from the value then). Plain fields only; `secure_submit` refuses it. Like `set_text`: cut at `max_length`, caret at the end, no undo history, no `on_change`; hidden and disabled fields are seeded too. Later changes to the value are ignored and an emptied field stays empty: use `set_text` to push new text. Read without subscribing: writing the signal alone does not re-resolve the field |
| `disabled` | `true`: the field draws as usual but takes no focus. Tab skips it, a press and `autofocus` pass over it, `:request()` finds nothing, and no caret shows. A focused field that becomes disabled loses focus and keeps its draft. A disabled `secure_submit` field is not a destination. `set_text` still reaches it. Dim it by binding colours to the same signal |
| `max_length` | Most grapheme clusters the field holds; `0` is unlimited. Typing, paste, IME commits and `set_text` cut the insert at the limit, secure fields included. Lowering it below the current text keeps that text: only the insert is limited, so edits can then only shorten it. The cut is silent: a limit below a password's length truncates it, on a lock field too |
| `secure_submit`, `mask_character`, `mask_slots` | See [secure fields](#secure-fields) |
| `placeholder`, `placeholder_color`, `font_size`, `foreground`, `text_align` | Appearance; see [textfield](../nodes/textfield.md) |

| Key | Plain field | Secure field |
| :--- | :--- | :--- |
| Text | Inserts at the caret, replacing a selection; `on_change` | Appends |
| Enter | `on_submit`, then clears | Sends |
| Escape | Clears; with `on_cancel`, also drops focus | Clears, stays armed, `on_cancel` |
| Backspace, Delete | One character, or the selection | Backspace only |
| Ctrl+Backspace, Ctrl+Delete | One word | Nothing |
| Left, Right, Home, End | Move the caret; Ctrl+Left/Right by word; Shift selects. Left, Right, Home and End with nowhere to go (nothing selected, no Shift) pass up to `on_key` | Nothing |
| Ctrl+A | Selects all | Nothing |
| Ctrl+Z, Ctrl+Shift+Z, Ctrl+Y | Undo or redo the last plain edits; `on_change` | Nothing |
| Ctrl+C | Copies selected text | Nothing |
| Ctrl+X | Copies selected text and deletes it as one undo step; `on_change`. Nothing without a selection | Nothing |
| Ctrl+V | Replaces selection with clipboard text; `on_change` | Appends clipboard text to the native buffer |
| Up, Down, Page Up, Page Down | Pass up to `on_key` | Nothing |
| Multiline: Return, Up, Down, Home, End | Return inserts a newline and `submit_key` submits; Up and Down move by visual row (from the first or last row they pass up to `on_key`); Home and End go to the row's ends and stay in the field, while Ctrl+Home and Ctrl+End go to the text's ends (passing up to `on_key` when already there with nothing selected and Shift up) | Never multiline |
| Tab, Shift+Tab | Moves between controls; when the field is the only control, passes up to `on_key` (`"ISO_Left_Tab"` for Shift+Tab) | Moves between controls |
| Any other Ctrl chord | Left to the compositor | Same |

**Selection and clipboard.** Dragging or Shift+clicking with the pointer selects too. A
double-click selects the word under the pointer (a space run or a single punctuation mark when it
lands on one), and a triple-click the line: newline to newline in a multiline field, all the text in
a single-line one. Presses within 400 ms and 4 logical pixels of the last on the same field form a
series, and a fourth starts over as a single click. Dragging or Shift+clicking after a double or
triple click grows the selection by whole words or lines. Paste accepts up to 64 KiB of valid UTF-8
without control characters (a multiline field also takes newlines; `\r\n` and `\r` become `\n`).
A paste is dropped if the selection, field,
or keyboard focus changes before the read ends. Copy and cut work only with a plain-field selection.
`has_selection(name)` is a read-only boolean signal, `false` until the plain field whose `focus_target`
is `name` holds the keyboard and has text selected. It survives reloads.
Editing keys repeat while held; Escape, undo and redo do not.
The undo stack retains at most 100 snapshots and 1 MiB of saved text. Submit, leaving the
field, and fresh autofocus clear that history. When text-input-v3 enters the field's own surface,
composition appears underlined. Preedit alone does not call
`on_change`; committed text and surrounding deletions do. Raw typing
resumes when composition ends. A pointer press or Escape discards uncommitted composition.
Secure fields do not use an IME.

**Draft lifetime.** Each field keeps its own draft. Clicking elsewhere, moving to another field, or
the surface losing the keyboard stops typing but keeps the draft; focusing the field again resumes
it, though a click that returns to a field puts the caret where it was left. Undo history does not
survive leaving a field. Enter and Escape clear it. An `autofocus` arm
starts it empty. It is dropped when the field's node leaves the tree or its surface closes.
Restoring a draft is silent: `on_change` does not fire, so reset a field with `set_text`.

To return typing to a field after a click changes the view, give the field the handle and call `:request()` from the
`on_click`. `focus_target("")` and a `focus_target` property that is not a handle raise. The
`focus_target` row above lists the callbacks that can request; `on_drag` and the `on_change` an `autofocus` arm or
`set_text` fires cannot. An `on_press` request does not wait for the keyboard. If the press is what brings it to the
panel, by focusing the panel or closing a popup that held it, it can arrive too late and the request is lost: use
`on_click` there. Requests from anywhere else (`MANTLE_LOG=debug` names those), to a hidden or masked field, to a
field in another surface (from a panel to its popup, or back), or from a surface that neither has the keyboard nor is
a popup under the one that does, do nothing. A field in a popup that should take the keys on opening uses `autofocus = true`, which works while
the panel has the keyboard, unless the panel shows an `autofocus` of its own or one of its fields is being typed in.
A popup that gets the keyboard itself, as a grabbing one does on niri, uses its own `autofocus` whatever the panel has.

```lua
local search_focus = focus_target("search")

return panel {
    id = "search",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = row { children = {
        textfield {
            focus_target = search_focus,
            autofocus = true,
            width = 180,
            height = 32,
            on_change = function() end,
        },
        rect {
            on_click = function() search_focus:request() end,
            children = { text { content = "Return to search" } },
        },
    } },
}
```

A Cut button that shows whether it can act:

```lua
local note = focus_target("note")
local selected = has_selection("note")

return panel {
    id = "note",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = row { children = {
        textfield { focus_target = note, width = 180, height = 32, on_change = function() end },
        rect {
            on_click = function()
                note:request()
                note:cut()
            end,
            children = { text { content = selected:map(function(on) return on and "Cut" or "Nothing selected" end) } },
        },
    } },
}
```

A right-click menu on a field. The press focuses the field without clearing a selection it lands in, so
`:cut()` acts on it:

```lua
local note = focus_target("note")
local menu = state("note_menu", false)
return panel {
    id = "note",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = column { children = {
        textfield {
            focus_target = note,
            width = 180,
            height = 32,
            on_change = function() end,
            on_click = function(_, button)
                if button == "right" then menu:set(true) end
            end,
        },
        row {
            visible = menu,
            children = {
                rect {
                    on_click = function() note:request(); note:cut(); menu:set(false) end,
                    children = { text { content = "Cut" } },
                },
            },
        },
    } },
}
```

`focus_target` and `autofocus` also work on any [focusable control](#keyboard-controls-and-accessibility). A request
from a key callback shows the outline, so Lua can rove focus with the arrow keys. On a node that takes no focus they
do nothing, and `set_text` does nothing on a control.

```lua
local next_button = focus_target("next")

return panel {
    id = "toolbar",
    layer = "top",
    keyboard_interactivity = "on_demand",
    child = row { children = {
        rect {
            accessible_name = "First",
            autofocus = true,
            width = 40,
            height = 32,
            on_key = function(key)
                if key.name == "Right" then next_button:request() return true end
            end,
        },
        rect { accessible_name = "Next", focus_target = next_button, width = 40, height = 32, on_key = function() end },
    } },
}
```

A search field that picks from a list moves the selection with `on_key` and closes on a second
Escape. The [app launcher](../cookbook/launcher.md) recipe is the full version.

```lua
local query = state("query", "")
local selected = state("selected", 1)
local open = state("launcher_open", true)

return textfield {
    width = 240,
    height = 32,
    placeholder = "Search apps",
    autofocus = true,
    on_change = function(text)
        query:set(text)
        selected:set(1)
    end,
    on_key = function(key)
        local step = ({ Up = -1, Down = 1 })[key.name]
        if step then selected:set(math.max(1, selected:get() + step)) end
    end,
    -- First Escape clears the text; a second one, on an empty field, closes.
    on_cancel = function(cleared)
        if not cleared then open:set(false) end
    end,
}
```

## Secure fields

`secure_submit = { capability, action }` turns a `textfield` into a password field. Its keys go to
a native buffer and leave the Renderer as one message to that target; no Lua value ever holds the
secret or its length.

| Target | Effect |
| :--- | :--- |
| `{ capability = "lock", action = "authenticate" }` | Checked by PAM; success unlocks the session. A `lock` surface needs exactly one reachable field with this target ([lock](../surfaces/lock.md)) |
| `{ capability = "polkit", action = "authenticate" }` | Answers the current polkit request ([polkit](../capabilities/polkit.md)) |
| `{ capability = "greeter", action = "authenticate" }` | Answers greetd's current prompt in a login screen ([greeter](../capabilities/greeter.md)) |
| `{ capability = "network", action = "connect" }` | The password for the network being joined ([network](../capabilities/network.md)) |
| `{ capability = "network", action = "vpn_secret", name = request.id .. "/" .. field }` | One secret of a VPN activation's pending request ([network](../capabilities/network.md)) |
| `{ capability = "bluetooth", action = "pair", name = request.id .. "/" .. request.mac }` | Answers a Bluetooth PIN or passkey entry request ([bluetooth](../capabilities/bluetooth.md)) |
| `{ capability = "secrets", action = "store", name = "mail" }` | Stores a named value in the session Secret Service ([secrets](../capabilities/secrets.md)) |
| Any other pair | Refused when the field is laid out, so no password is typed into nowhere |

| Rule | Detail |
| :--- | :--- |
| Arming | When the surface gains keyboard focus, the sole visible secure field in it (and in popups shown under it) is armed with no click. With two or more, a press picks one. A field revealed later under existing focus arms if none is armed, and takes the keys from the field or button that had them, even when typing in that field revealed it. One already shown that becomes enabled takes them from no field or button the user chose. One disabled while its answer is checked gets them back when enabled, and until then no plain field takes a key unless the user picks it |
| Keys | Typed text appends, Backspace removes one character, Escape clears the buffer, stays armed and calls the field's `on_cancel(cleared)`. There is no caret or selection, and no `on_key`, not even while the field is disabled to check what was sent; `on_change` and `on_submit` never fire |
| Sending | Enter, or a click on a `submits_secure = true` node, sends the buffer and wipes it. An empty buffer is sent only to `network`/`connect`, where it joins an open network, and to `greeter`/`authenticate`, where it logs in an account that has no password |
| Focus | A click on anything but a field keeps the field armed, so a `submits_secure = true` node works. Tab to a named button keeps the buffer too: typing stops, Enter on a `submits_secure = true` button sends it, and Escape still clears it and calls `on_cancel`. Focusing another field, plain or secure, or the keyboard leaving the surface, disarms it and wipes the buffer. After a plain field took over, by Tab or a click (one that brings the keyboard included), it arms again once no field or button holds focus, it hides and shows, or the keyboard leaves and comes back |
| Priority | While a secure field is armed, plain fields in the same focus take no keys |
| `on_escape` | A surface's `on_escape` fires when the buffer is empty and the field has no `on_cancel`, so it reveals that one bit (ADR-0320) |
| `mask_character` | Drawn once per typed character. Default `"•"`; only the first character counts; `""` draws nothing and hides the length. Only secure fields draw it. An empty field shows its `placeholder` |
| `mask_slots` | Your own nodes per typed character, with a fade and a cursor, instead of `mask_character` ([mask slots](../nodes/textfield.md#mask-slots)) |
| `masked` | `false` draws the typed text instead of the mask, for a PAM prompt meant to be seen (`prompt.echo`). Keys, sending and the no-IME rule stay the same, and the text still never reaches Lua. Turning it off wipes what was typed under the mask, so a password typed early is never shown |

```lua
return lock {
    id = "lock",
    child = column {
        width = "fill",
        height = "fill",
        align_h = "center",
        align_v = "center",
        spacing = 12,
        background = "#11111b",
        children = {
            textfield {
                width = 280,
                height = 40,
                placeholder = "Password",
                accessible_name = "Password",
                mask_character = "•",
                secure_submit = { capability = "lock", action = "authenticate" },
            },
            rect {
                padding = 8,
                radius = 8,
                background = "#89b4fa",
                submits_secure = true,
                accessible_name = "Unlock",
                children = { text { content = "Unlock", foreground = "#11111b" } },
            },
        },
    },
}
```

## How do I…

| Task | Answer |
| :--- | :--- |
| Make a slider | The example under [pointer](#pointer) |
| Move a selection through a list with the arrow keys | `on_key` on the field ([key handlers](#key-handlers)); the [app launcher](../cookbook/launcher.md) adds `scroll(name):reveal` |
| Close a search box on a second Escape | The same example: `on_cancel(cleared)` closes only when `cleared` is `false` |
| Let Escape reach the surface from a field | `escape = "pass"` on the `textfield` |
| Handle arrows or shortcuts on a custom control | `on_key` ([key handlers](#key-handlers)) |
| Record a shortcut the compositor already binds | `inhibit_shortcuts` on the surface ([compositor shortcuts](#compositor-shortcuts)) |
| Close a dialog or menu on Escape | `on_escape` on the surface ([keyboard controls](#keyboard-controls-and-accessibility)) |
| Ask for a password | The lock example under [secure fields](#secure-fields) |
| Reach a button by keyboard or screen reader | Give the node with `on_click` or `submits_secure` an `accessible_name` ([keyboard controls](#keyboard-controls-and-accessibility)) |
| Hide or restyle the focus outline | `focus_ring = false` on the control, and style a wrapper from `focus_visible(name)`, or `focused(name)` to track any focus ([keyboard controls](#keyboard-controls-and-accessibility)) |
| Show a tooltip on hover | [Tooltip](../surfaces/popup.md), with `hover_rect` as the anchor |
| Open a menu on right click | Below |
| Reorder a list by dragging | Below |

**Right-click menu.** `on_click` reports the mouse button and the node's rect, which is what a
[popup](../surfaces/popup.md)'s `anchor_rect` wants. The click is a pointer release, so the popup may
take its grab. This menu hangs from the node. To open it at the click instead, take `on_click`'s third
argument, `pointer`, which counts from the node's corner, and anchor to
`{ x = rect.x + pointer.x, y = rect.y + pointer.y, width = 1, height = 1 }`. Both ignore transforms, so
this is off on a node that is scaled, rotated or translated, or inside one.

<!-- shot-alt: A context menu with New window and Downloads open beneath a Files button with a folder icon. -->
```lua,shot
local menu_open = state("context_open", false)
local menu_at = state("context_at", { x = 0, y = 0, width = 1, height = 1 })

local function item(label, run)
    return rect {
        width = "fill",
        padding = 8,
        radius = 6,
        on_click = function()
            menu_open:set(false)
            run()
        end,
        children = { text { content = label, foreground = "#cdd6f4" } },
    }
end

local files = row {
    padding = 8,
    spacing = 8,
    radius = 8,
    background = "#1e1e2e",
    on_click = function(rect, which)
        if which == "right" then
            menu_at:set(rect)
            menu_open:set(true)
        else
            process.detach("nautilus", {})
        end
    end,
    children = {
        icon { name = "folder", size = 18, align_v = "center" },
        text { content = "Files", foreground = "#cdd6f4", align_v = "center" },
    },
}

return {
    panel { id = "bar", layer = "top", anchor = { top = true }, child = files },
    popup {
        id = "files_menu",
        parent = "bar",
        anchor_rect = menu_at,
        anchor = "bottom",
        gravity = "bottom_right",
        offset = { y = 4 },
        visible = menu_open,
        on_dismiss = function() menu_open:set(false) end,
        child = column {
            width = 160,
            padding = 4,
            radius = 10,
            background = "#1e1e2e",
            border_width = 1,
            border_color = "#45475a",
            children = {
                item("New window", function() process.detach("nautilus", { "--new-window" }) end),
                item("Downloads", function() process.detach("nautilus", { os.getenv("HOME") .. "/Downloads" }) end),
            },
        },
    },
}
```

**Drag to reorder.** Each row is an `on_drag` node in a keyed [`list`](../nodes/list.md). `pointer` is
measured against the row's current slot, so `pointer.y` divided by the row pitch counts the rows to
move from where it is now; offsetting from the slot at the press would undo each move on the next
motion. The dragged row jumps slot by slot rather than following the pointer; to make it follow, also bind
its `translate` to the drag offset. To move something to another surface or app, use
[`on_drag_out`](#dragging-out).

```lua
local items = state("order", { "Music", "Mail", "Files", "Terminal" })
local STEP = 32 -- row height 28 + spacing 4

local function index_of(name)
    for index, other in ipairs(items:get()) do
        if other == name then return index end
    end
end

local function row_for(name)
    return rect {
        width = 200,
        height = 28,
        padding = 6,
        background = "#313244",
        cursor = "grab",
        on_drag = function(_, pointer, phase)
            if phase ~= "move" then return end
            -- `pointer` is relative to the row's current slot, so the offset counts rows from there.
            local order = { table.unpack(items:get()) }
            local now = index_of(name)
            local target = math.max(1, math.min(#order, now + math.floor(pointer.y / STEP)))
            if target ~= now then
                table.insert(order, target, table.remove(order, now))
                items:set(order)
            end
        end,
        children = { text { content = name } },
    }
end

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true },
    child = list { spacing = 4, items = items, each = row_for, key = function(name) return name end },
}
```

## Gotchas

| Trap | Fix |
| :--- | :--- |
| A `textfield` is invisible or cannot be clicked | It has no intrinsic width. Give it `width` |
| A field in a panel shows no caret and takes no keys | Set the panel's `keyboard_interactivity` to `"on_demand"` (or `"exclusive"` for a modal) |
| A field with only `on_key`/`on_cancel` ignores clicks | Add `on_change` or `on_submit` |
| Tab skips a button, or Tab does nothing | Give the button an `accessible_name`, and the panel a `keyboard_interactivity` other than `"none"` |
| A clicked or `autofocus` field shows no focus outline | The outline follows keyboard navigation only. Bind `focus_visible(name)` to draw your own ring by the same rule, or `focused(name)` for a style that tracks any focus |
| Tab stopped reaching `on_key` | With two or more controls in the focus scope, Tab moves focus instead. It reaches `on_key` only when the focused node is the sole control, or with Ctrl, Alt or Super held |
| The mouse wheel does nothing over a scrolling `row` | Rows scroll on the horizontal axis. Use a `column`, or an `on_wheel` on a node around it that moves the row |
| A `scroll` container never scrolls | Bound its size on the scroll axis; content-sized means nothing overflows |
| `on_hover` is refused | Add `hover = hover("name")` on the same node |
| A container's hover stays on while the pointer is over a child | Hover covers the whole subtree. Give the child its own `hover` for innermost-only behaviour |
| A click is lost when the node grows on press | The release must land on the same laid-out box. Animate `scale` instead |
| A tooltip or menu anchored to a scaled node is off | Rects are laid-out boxes before transforms. Anchor on an untransformed parent |
| Lua needs to prefill or clear a field | Call `focus_target(name):set_text(text)`; `""` clears. `autofocus` also re-arms empty, and Escape and Enter clear |
| A typed password shows up in `on_change` | It cannot: a `secure_submit` field never calls it. Plain fields also stop taking keys while a secure field is armed |

See also: [nodes](../nodes/index.md) ([`textfield`](../nodes/textfield.md), [`list`](../nodes/list.md)), [surfaces](../surfaces/index.md)
(`keyboard_interactivity`, popups, lock), [signals](signals.md) (state the handlers write),
[animation](animation.md) (press and hover motion), [capabilities](../capabilities/index.md) ([`lock`](../capabilities/lock.md),
[`polkit`](../capabilities/polkit.md), [`network`](../capabilities/network.md)).

Source: [pointer](../../renderer/src/wayland/input/pointer/mod.rs), [press and click](../../renderer/src/wayland/input/pointer/press.rs), [callbacks](../../renderer/src/wayland/input/pointer/callbacks.rs), [wheel](../../renderer/src/wayland/input/pointer/wheel.rs), [touch](../../renderer/src/wayland/input/pointer/touch.rs),
[keyboard](../../renderer/src/wayland/input/keyboard/mod.rs), [compositor shortcuts](../../renderer/src/wayland/shortcuts.rs), [text fields](../../renderer/src/wayland/input/keyboard/plain.rs),
[secure fields](../../renderer/src/wayland/input/keyboard/secure.rs), [hit testing](../../renderer/src/layout/hit.rs),
[hover](../../renderer/src/layout/hover.rs), [scroll](../../renderer/src/layout/scene/scroll.rs).
