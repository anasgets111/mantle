-- Demo: fed `mock_updates` in `mantle.updates`' shape, so the take installs nothing.
local theme = require("theme")
local target = require("targets")
local layout = require("layout")
local marks = require("marks")

local placed = layout.placed("updates")

local updates = state("mock_updates", { packages = {}, installing = false })
local open = state("updates_open", false)
local mapped = computed({ open, delay(open, 300) }, function(now, was) return now or was end)

local badge = marks.capsule {
    geometry = target("updates"),
    visible = updates:map(function(u) return #u.packages > 0 or u.installing end),
    padding = { left = 14, right = 18 },
    background = theme.surface,
    children = {
        row {
            height = "fill",
            spacing = 10,
            children = {
                icon {
                    name = "software-update-available-symbolic",
                    size = 22,
                    align_v = "center",
                    foreground = theme.accent,
                },
                text {
                    content = updates:map(function(u)
                        if u.installing then
                            return string.format("%d/%d", u.install_current_step, u.install_total_steps)
                        end
                        return tostring(#u.packages)
                    end),
                    align_v = "center",
                    font_size = 18,
                    font_weight = 700,
                    foreground = theme.text,
                },
            },
        },
    },
}

local function package_row(p)
    return row {
        width = "fill",
        spacing = 12,
        children = {
            text { content = p.name, font_size = 20, foreground = theme.text },
            rect { width = "fill" },
            text { content = p.old_version, font_size = 17, foreground = theme.muted },
            text { content = "→", font_size = 17, foreground = theme.muted },
            text { content = p.new_version, font_size = 17, foreground = theme.success },
        },
    }
end

local popover = panel {
    id = "updates",
    layer = "overlay",
    anchor = { top = true, left = true },
    margin = placed:map(function(p) return { top = p.top, left = p.left } end),
    visible = mapped,
    child = column {
        width = placed:map(function(p) return p.width end),
        padding = { top = 14 },
        children = { column(marks.dropdown(open, {
            width = "fill",
            padding = 26,
            spacing = 16,
            shape = { commands = {
                { op = "M",      points = { 0, 28 } },
                { op = "corner", points = { 0, 0 },                              radius = 28 },
                { op = "corner", points = { { from = "right", px = -84 }, 0 },   radius = 4 },
                { op = "corner", points = { { from = "right", px = -66 }, -12 }, radius = 3 },
                { op = "corner", points = { { from = "right", px = -48 }, 0 },   radius = 4 },
                { op = "corner", points = { "100%", 0 },                         radius = 28 },
                { op = "corner", points = { "100%", "100%" },                    radius = 28 },
                { op = "corner", points = { 0, "100%" },                         radius = 28 },
                { op = "Z",      points = {} },
            } },
            children = updates:map(function(u)
                local done = not u.installing and #u.packages == 0
                local out = {
                    text {
                        content = u.installing and ("Installing " .. u.install_current_package)
                            or done and "Up to date"
                            or string.format("%d updates", #u.packages),
                        font_size = 28,
                        font_weight = 800,
                        foreground = done and theme.success or theme.text,
                    },
                }
                if u.installing then
                    local percent = u.install_current_step * 100 // math.max(1, u.install_total_steps)
                    out[#out + 1] = marks.level_bar(8, theme.surface, string.format("%d%%", percent), 500)
                end
                for _, p in ipairs(u.packages) do
                    out[#out + 1] = package_row(p)
                end
                if not u.installing and #u.packages > 0 then
                    out[#out + 1] = rect {
                        geometry = target("updates:install"),
                        width = "fill",
                        height = 56,
                        radius = 16,
                        margin = { top = 6 },
                        background = theme.accent,
                        -- No `on_click`: the list is a mock, and a click would upgrade the real system.
                        children = {
                            text {
                                content = "Update all",
                                align_h = "center",
                                align_v = "center",
                                font_size = 22,
                                font_weight = 700,
                                foreground = theme.crust,
                            },
                        },
                    }
                end
                return out
            end),
        })) },
    },
}

return { badge = badge, popover = popover }
