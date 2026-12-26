-- Demo: fed `mock_idle` in `mantle.idle`'s shape, so the take needs no real inhibitor.
local theme = require("theme")
local target = require("targets")
local marks = require("marks")
local idle = state("mock_idle", { inhibited = false, inhibitors = {} })

local indicator = marks.capsule {
    geometry = target("idle"),
    visible = idle:map(function(i) return i.inhibited end),
    padding = { left = 16, right = 18 },
    background = theme.caution,
    children = {
        row {
            height = "fill",
            spacing = 10,
            children = {
                icon {
                    name = "view-reveal-symbolic",
                    size = 24,
                    align_v = "center",
                    foreground = theme.crust,
                },
                text {
                    content = idle:map(function(i)
                        local holder = i.inhibitors[1]
                        if not holder then return "Kept awake" end
                        return holder.why ~= "" and (holder.who .. " · " .. holder.why) or holder.who
                    end),
                    align_v = "center",
                    font_size = 20,
                    font_weight = 700,
                    foreground = theme.crust,
                },
            },
        },
    },
}

return { indicator = indicator }
