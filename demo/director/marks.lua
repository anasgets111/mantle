-- Looks shared by the demo shell's stages and the director's mockups.
local theme = require("theme")

local M = {}

-- `count` dots of `px`, each popping in as it is typed.
function M.dots(count, px)
    local out = {}
    for k = 1, count do
        out[k] = rect {
            id = "dot:" .. k,
            width = px,
            height = px,
            radius = px / 2,
            align_v = "center",
            background = theme.text,
            scale = 1,
            animate = { scale = { duration = 220, easing = "out_back", from = 0 } },
        }
    end
    return out
end

-- A `px` disc of `color` holding the first character of `name`.
function M.avatar(name, color, px)
    return rect {
        width = px,
        height = px,
        radius = px / 2,
        background = color,
        align_h = "center",
        align_v = "center",
        children = {
            text {
                content = name:match("^[%z\1-\127\194-\244][\128-\191]*") or "?",
                align_h = "center",
                align_v = "center",
                font_size = math.floor(px * 0.44),
                font_weight = 700,
                foreground = theme.crust,
            },
        },
    }
end

-- `props` with the look of a dropdown card, which fades and drops in while `open`.
---@param open Signal<boolean>
---@param props table
function M.dropdown(open, props)
    props.background = theme.fade("crust", "e6")
    props.border_width = 1
    props.border_color = theme.overlay
    props.opacity = open:map(function(on) return on and 1 or 0 end)
    props.translate = open:map(function(on) return { y = on and 0 or -20 } end)
    props.animate = {
        opacity = { duration = 200, from = 0 },
        translate = { spring = { stiffness = 260, damping = 17 }, from = { y = -20 } },
    }
    return props
end

-- A bar capsule that pops in; `props` adds its padding, background, children and any more `animate`.
---@param props table
function M.capsule(props)
    props.margin = { right = 14 }
    props.height = 40
    props.align_v = "center"
    props.radius = 20
    props.clip = "box"
    props.scale = 1
    props.animate = props.animate or {}
    props.animate.scale = { duration = 320, easing = "out_back", from = 0.5 }
    props.animate.width = { duration = 260, easing = "out_cubic" }
    return rect(props)
end

-- A `track`-colored bar filled to `width`, a percentage that glides over `duration` ms.
function M.level_bar(height, track, width, duration, align_v)
    return rect {
        width = "fill",
        height = height,
        radius = height // 2,
        align_v = align_v,
        background = track,
        children = {
            rect {
                height = "fill",
                radius = height // 2,
                background = theme.accent,
                width = width,
                animate = { width = { duration = duration, easing = "out_cubic" } },
            },
        },
    }
end

return M
