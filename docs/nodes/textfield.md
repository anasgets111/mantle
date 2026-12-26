# textfield

A text input: a search box, a launcher query, a password, or with [`multiline`](#multiline) a
message box. The engine holds what the user types (the *draft*); Lua sees it through callbacks and
sets it only with [`focus_target(name):set_text`](../guide/input.md#text-fields). Focus, editing
keys, the draft's lifetime and password fields are on [input](../guide/input.md#text-fields).

A launcher: the field filters a list as the user types, the arrow keys move a selection, Enter
launches.

<!-- shot-alt: A search field with a list of matching apps below it. -->
```lua,shot
local apps = { "Firefox", "Files", "Terminal", "Text Editor", "Settings" }
local query = state("query", "")
local selected = state("selected", 1)

local matches = query:map(function(q)
    local out = {}
    for _, name in ipairs(apps) do
        if name:lower():find((q or ""):lower(), 1, true) then out[#out + 1] = name end
    end
    return out
end)

local launcher = column { width = 320, padding = 12, spacing = 8, background = "#1E1E2E", radius = 12, children = {
    rect { width = "fill", padding = { left = 10, right = 10 }, radius = 8, background = "#313244", children = {
        textfield {
            width = "fill",
            height = 36,
            font_size = 14,
            foreground = "#CDD6F4",
            placeholder = "Search…",
            autofocus = true,
            on_change = function(text) query:set(text); selected:set(1) end,
            on_key = function(key)
                if key.name == "Down" then selected:set(math.min(#matches:get(), selected:get() + 1))
                elseif key.name == "Up" then selected:set(math.max(1, selected:get() - 1)) end
            end,
            on_submit = function() print("launch", matches:get()[selected:get()]) end,
        },
    } },
    list {
        width = "fill",
        items = matches,
        key = function(name) return name end,
        each = function(name)
            return rect {
                width = "fill", padding = { left = 10, right = 10, top = 6, bottom = 6 }, radius = 8,
                background = computed({ matches, selected }, function(found, index)
                    return found[index] == name and "#45475A" or "#00000000"
                end),
                children = { text { content = name, foreground = "#CDD6F4" } },
            }
        end,
    },
} }

return { panel { id = "launcher", layer = "top", anchor = { top = true },
    keyboard_interactivity = "on_demand", child = launcher } }
```

The image shows the empty search field and unfiltered list. Typing updates the list through
`on_change`. The panel needs `keyboard_interactivity` for the field to get keys
([panel](../surfaces/panel.md)).

## Properties

`textfield` takes the [common properties](index.md#common-properties), plus:

<!-- Generated from renderer/src/layout/node/properties.rs by `just stubs`: edit the table there. -->
| Property | Type | Default | Behaviour |
| :--- | :--- | :--- | :--- |
| `font` | `string\|Bound` | The `fonts` chain | Family placed before the `fonts` chain. `""` raises; an unknown family falls back to the chain |
| `font_size` | `number\|Bound`, `[1, 8192]` | `12` | Text size in logical pixels. A `textfield` sizes its placeholder with it |
| `line_height` | `number\|Bound`, `[0.1, 10]` | `1.2` | Line height as a multiple of `font_size` |
| `letter_spacing` | `number\|Bound`, `[-100, 100]` | `0` | Extra space between characters in logical pixels. Negative values tighten text |
| `font_weight` | `number\|Bound`, `[1, 1000]` | `400` | Font weight. A run with `bold = true` uses weight 700 |
| `italic` | `boolean\|Bound` | `false` | Use the family's italic face when available. A run with `italic = true` stays italic |
| `font_variations` | `table<string, number>\|Bound` | `{}` | OpenType variation axes by 4-character tag (`{ FILL = 1, GRAD = -25, opsz = 24 }`), as CSS `font-variation-settings`. Values clamp to each face's range; axes a face lacks are ignored. An explicit `wght` overrides `font_weight` and bold runs. Changes snap; see [variable fonts](text.md#variable-fonts) |
| `foreground` | `Color\|Bound` | `"#FFFFFF"` | A [colour](../guide/paint.md#colours); a run's `color` overrides it, and a `textfield`'s placeholder takes it unless `placeholder_color` is set |
| `text_align` | `"start"\|"center"\|"end"\|Bound` | `"start"` | Aligns lines inside the node's own box; `"start"`/`"end"` follow each line's reading direction. Matters only when the box is wider than the text |
| `placeholder` | `string\|Bound` | `""` | Shown while the field is empty, focused or not. Never submitted |
| `placeholder_color` | `Color\|Bound` | `foreground` | Colour of the placeholder |
| `caret` | `Caret\|Bound` | None | The caret bar: `{ color, width, height, radius }`. `color` defaults to `foreground`; `width` is px, default a sixteenth of `font_size` rounded, at least `1`. `height` is px, or a fraction of the line height when `1` or less; default the whole line, centred on it. `radius` is px, default `0`. Each key takes a signal. Paint only: `animate` snaps it |
| `selection` | `Selection\|Bound` | None | The selection's ink: `{ background, foreground }`. `background` is the highlight, used as given (add alpha to tint); default the field's `foreground` at 30% alpha. `foreground` colours the selected glyphs; default the text colour. Each key takes a signal. Paint only: `animate` snaps it |
| `disabled` | `boolean\|Bound` | `false` | Renders like a field but takes no keyboard focus (Tab skips it, a press does not focus it, `focus_target` requests and `autofocus` pass over it) and draws no caret; `set_text` still reaches it. A focused field that becomes disabled loses focus and keeps its draft. Dim it yourself by binding colours to the same signal |
| `max_length` | `number\|Bound` | `0` | Most grapheme clusters the field holds; `0` is unlimited and a negative value is refused. Typing, paste, IME commits and `focus_target(name):set_text(text)` cut what they insert at the limit, secure fields included. Lowering it below the current text keeps that text; edits can then only shorten it. The cut is silent, so a limit below a password's length truncates it |
| `multiline` | `boolean\|Bound` | `false` | Plain fields only: wrap the draft at the field's width and take newlines. Return inserts one and `submit_key` submits; Up and Down move by visual row, Home and End to its ends, Ctrl+Home and Ctrl+End to the text's. Paste and IME commits keep newlines, `\r\n` and `\r` as `\n`. The field grows from `min_lines` to `max_lines` rows; past that, or at a fixed `height`, its rows scroll to keep the caret in view, and the wheel scrolls them. Refused with `secure_submit` |
| `min_lines` | `number\|Bound` | `1` | Ignored without `multiline`: the fewest rows the field is tall; `0` is `1`, a negative value is refused |
| `max_lines` | `number\|Bound` | `0` | Ignored without `multiline`: the most rows the field grows to before its rows scroll; `0` is unlimited, a negative value or one below `min_lines` is refused |
| `submit_key` | `"ctrl+return"\|"return"\|Bound` | `"ctrl+return"` | Ignored without `multiline`: the chord that submits. `"ctrl+return"` leaves Return to insert a newline; `"return"` submits on Return and Shift+Return inserts the newline |
| `initial_text` | `string\|Bound` | `""` | Plain fields only: seeds the draft once, when the field enters the tree (a new node: a changed `id` or `key` counts as new), with the value at that moment, read without subscribing: writing the signal alone does not re-resolve the field. Later changes are ignored and an emptied field stays empty; `set_text` pushes new text. Like `set_text`: cut at `max_length`, caret at the end, no undo history, no `on_change`; hidden and disabled fields are seeded too. Refused with `secure_submit`, control characters (but `\n` in a `multiline` field) and over 64 KiB |
| `on_change` | `fun(text: string)` | None | Full text after every edit |
| `on_submit` | `fun(text: string)` | None | Enter (in a `multiline` field, `submit_key`) with the full text; the field stays focused and clears. Never fires on a `secure_submit` field |
| `escape` | `"clear"\|"blur"\|"pass"\|Bound` | `"clear"` | What Escape does in a plain field. `"clear"` empties the draft (`on_change("")` if it had text), then gives up focus if `on_cancel` is set. `"blur"` keeps the draft and gives up focus. `"pass"` keeps both and does not take the key: it goes up through `on_key`, then to the surface's `on_escape`. A `secure_submit` field ignores it and always scrubs and stays armed. Read when the field takes focus |
| `on_cancel` | `fun(cleared: boolean)` | None | Escape; `cleared` says whether it removed text. A plain field clears (firing `on_change("")` only if there was text), gives up focus, then calls this. A `secure_submit` field scrubs and stays armed. Without it Escape clears and keeps focus |
| `secure_submit` | `{ capability: string, action: string, name?: string }\|Bound` | None | Makes the field masked; bytes never reach Lua. Targets: `lock`/`authenticate`, `polkit`/`authenticate`, `greeter`/`authenticate`, `network`/`connect`, `network`/`vpn_secret` with a request id and key in `name`, `secrets`/`store` with a public `name`, or `bluetooth`/`pair` with a request id and MAC in `name` ([secure fields](../guide/input.md#secure-fields)) |
| `mask_character` | `string\|Bound` | `"•"` | Drawn per typed character in a `secure_submit` field. Only the first character counts; `""` hides the length |
| `mask_slots` | `MaskSlots` | None | Nodes drawn per typed character instead of `mask_character`: `{ max, layout, empty, filled, cursor, fade }` ([mask slots](#mask-slots)). Never a signal |
| `masked` | `boolean\|Bound` | `true` | `false` draws a `secure_submit` field's typed text instead of the mask, for a prompt PAM shows (`prompt.echo`). Still no IME, caret or selection, and the text never reaches Lua. Turning it off scrubs what was typed under the mask. Ignored without `secure_submit` |
<!-- End of the generated table. -->

The field has no intrinsic width, so give it `width`; without `height` it is one line tall
(`font_size` times `line_height`), or a [multiline](#multiline) field's rows. It draws one line of
text and a caret, vertically centred (a multiline field: rows from the top), with the same
typography properties as [`text`](text.md), the draft, placeholder and mask alike, in the
[`fonts`](../guide/scripting.md#fonts) chain unless `font` names a family. Plain fields use
`zwp_text_input_v3` for composition when the compositor offers it, in a popup through the surface that
has the keyboard. There a secure field shown on that surface or any popup under it turns composition
off for the popups' plain fields. Raw keys stay active between compositions and are suppressed during pending or active
composition. Preedit text is underlined; commits and surrounding deletions call `on_change`. Secure
fields read `wl_keyboard` and never send their draft to an input method.

A field with none of `on_change`, `on_submit` and `secure_submit` never takes focus. The draft
follows the node, so give the field a stable `id` when siblings before it come and go
([identity](index.md#identity-and-reconciliation)).

## Multiline

`multiline = true` wraps the draft at the field's width. Return inserts a newline and Ctrl+Return
submits; `submit_key = "return"` swaps them, with Shift+Return inserting the newline. The field
grows from `min_lines` to `max_lines` rows; past that, or at a fixed `height`, its rows scroll to
keep the caret in view, and the wheel scrolls them. Up and Down move by visual row, Home and End
to its ends (staying in the field), and Ctrl+Home and Ctrl+End to the text's. Up on the first row,
Down on the last, and unshifted Ctrl+Home and Ctrl+End at the text's ends with nothing selected reach `on_key`. Paste,
input-method commits and `set_text` keep newlines; a `secure_submit` field cannot be multiline.

<!-- shot-alt: An empty three-row message box whose placeholder wraps onto a second row. -->
```lua,shot
local reply = column { width = 280, padding = 10, background = "#1E1E2E", radius = 12, children = {
    textfield {
        width = "fill",
        font_size = 14,
        foreground = "#CDD6F4",
        placeholder = "Write a reply. Return sends it, Shift+Return starts a new line.",
        multiline = true,
        min_lines = 3,
        max_lines = 8,
        submit_key = "return",
        on_submit = function(text) print("send", text) end,
    },
} }

return { panel { id = "reply", layer = "top", anchor = { bottom = true },
    keyboard_interactivity = "on_demand", child = reply } }
```

## Mask slots

`mask_slots` draws a [secure field](../guide/input.md#secure-fields)'s mask from your own nodes:

```lua
textfield {
    width = 280,
    height = 40,
    accessible_name = "Password",
    secure_submit = { capability = "lock", action = "authenticate" },
    mask_slots = {
        max = 12,
        layout = row { height = "fill", spacing = 8 },
        fade = 120,
        empty = function()
            return rect { width = 14, height = 14, radius = 7, align_v = "center", background = "#313244" }
        end,
        filled = function(index)
            return rect { width = 14, height = 14, radius = index % 2 == 0 and 3 or 7, background = "#cba6f7" }
        end,
        cursor = function()
            return rect { width = 14, height = 14, radius = 7, background = "#f9e2af", animate = {
                opacity = { duration = 1000, keyframes = { 1, 0.2, 1 }, loops = "infinite" },
            } }
        end,
    },
}
```

| Key | Behaviour |
| :--- | :--- |
| `max` | How many slots, 1 to 128. Typing past it lights nothing more |
| `layout` | The `rect`, `row` or `column` holding the slots, without `children`. Default: a wrapping `row` as wide as the field. In a taller `row`, centre the slots with `align_v` on `empty`'s `rect`, not on the row. In a `rect`, place each slot with its own `translate` or `margin` |
| `empty(index)` | Slot `index`, always drawn. Returns a `rect` |
| `filled(index)` | Drawn inside that `rect`, over its children, once the character is typed |
| `cursor(index)` | Optional. Drawn the same way in the slot the next character fills, while the field has the keyboard. It moves at once, and its `animate` loop runs in step in every slot |
| `fade` | How `filled` comes and goes: ms, or `{ duration, delay, easing }`, `duration` and `delay` together 1 to 1000 ms. Default: at once |

- `empty`, `filled` and `cursor` are functions; a plain node is refused. Each returns 64 nodes at most.
- Every template runs for every slot on each resolve of the field, whatever was typed, and never for a
  key. Lua cannot learn the length, so the count drives nothing else: no scale, no colour, no signal.
- `empty`'s `opacity` and transform apply to the other two. For a slot that is invisible until lit,
  give `empty` a size and no `background`.
- Sending, Escape and losing the keyboard clear every slot at once. Only Backspace fades one out.
- A loop costs frames while its field can show it: in `filled` or `cursor`, while the field has the
  keyboard and is masked; in `empty`, while it is masked.
- On several outputs only the field with the keyboard lights up.
- With `masked = false` the field shows its text, and no slots.
- Inside the slots use only `rect`, `row`, `column`, `text` and `path`, with size, spacing, paint,
  transform and `animate` properties. Anything that reports back, loads a file or reaches the
  compositor is refused: handlers, `id`, `geometry`, `settled`, `effect`, `mask`, images. `children`
  and `animate` must be literal tables, and `animate.exit` is refused.
- Slots take no input and are hidden from screen readers.
- `mask_slots` needs `secure_submit` and refuses `mask_character` and `placeholder`.

A handler in a slot is refused, by `mantle check` and at load:

```lua,must-fail
textfield {
    secure_submit = { capability = "lock", action = "authenticate" },
    mask_slots = {
        max = 4,
        empty = function() return rect { width = 10, height = 10 } end,
        filled = function() return rect { width = 10, height = 10, on_click = function() end } end,
    },
}
```

## How do I…

| Task | Answer |
| :--- | :--- |
| Filter a list as the user types | The example above: `on_change` sets a state, the list's `items` maps it |
| Move a selection with the arrow keys | `on_key` on the field, as above; pair it with `scroll(name):reveal` to keep the row in view ([input](../guide/input.md#text-fields)) |
| Focus the field when a panel opens | `autofocus = true` and a panel with `keyboard_interactivity` |
| Return keys to the field after a click | One `local h = focus_target("name")`: `focus_target = h` on the field, `h:request()` in the `on_click` ([input](../guide/input.md#text-fields)) |
| Close on a second Escape | `on_cancel(cleared)`: close only when `cleared` is `false` |
| Ask for a password | `secure_submit = { capability = "lock", action = "authenticate" }` ([secure fields](../guide/input.md#secure-fields)) |
| Submit a password from a button | `submits_secure = true` on the clickable node |
| Style the box around the field | Wrap it in a `rect` with `background`, `radius` and `border_*`; the field draws only text and caret |
| Debounce a search | [signals](../guide/signals.md#debounce-a-search) |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| The field does not appear | It has no intrinsic width. Give it `width` |
| Typing does nothing | The surface needs keyboard focus (`keyboard_interactivity` on a panel), and the field needs `on_change`, `on_submit` or `secure_submit` |
| `on_cancel` alone never fires | It does not make the field focusable. Add `on_change` or `on_submit` |
| You cannot read the draft from Lua | It arrives only through `on_change` and `on_submit`. `focus_target(name):set_text` writes it; Enter and Escape clear it; removing the node drops it |
| `on_submit` never fires on a password field | A `secure_submit` field sends to its capability instead |
| `background` on a `textfield` is refused | It is not a box. Wrap it in a `rect` |

See also: [input](../guide/input.md), [list](list.md), [text](text.md), [surfaces: panel](../surfaces/panel.md).

Source: [vocabulary](../../renderer/src/layout/node/properties.rs), [mask slots](../../renderer/src/layout/node/mask_slots.rs), [content parsers](../../renderer/src/layout/node/content.rs),
[secure_submit](../../renderer/src/layout/node/spec.rs), [plain fields](../../renderer/src/wayland/input/keyboard/plain.rs),
[focus](../../renderer/src/wayland/input/keyboard/focus.rs).
