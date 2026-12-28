-- Load without user input. Each chain runs only while its knob is on, so the `bar` scenario has
-- no driver wakes of its own.
local QUERIES = { "", "a", "al", "alp", "ec", "echo", "o 1", "tango", "", "mi", "mike 0", "zz" }

return function(mode, cal_hidden, listwin, gallery, theme, fx)
    local flip = state("hs_flip", false)
    local day = state("hs_cal_day", 1)
    local tick = 0
    local fx_tick = 0

    -- Runs `work` every `period` ms while `is_on(signal's value)`.
    -- Re-armed before the work, so a raise in the work (a blown CPU budget) cannot end the chain.
    local function chain(signal, is_on, period, work)
        local armed = false
        local function step()
            armed = is_on(signal:get())
            if not armed then return end
            timer(period, step)
            work()
        end
        local function arm()
            if armed or not is_on(signal:get()) then return end
            armed = true
            timer(period, step)
        end
        signal:on_change(arm)
        arm()
    end
    local function truthy(on) return on end

    -- Never reads `listwin.results`: that would run the fuzzy filter inside this callback's budget.
    chain(mode, function(name) return name == "busy" end, 100, function()
        tick = tick + 1
        listwin.pick((tick * 7) % 60 + 1)
        if tick % 2 == 0 then day:set(tick // 2 % 28 + 1) end
        if tick % 5 == 0 then
            listwin.query:set(QUERIES[tick // 5 % #QUERIES + 1])
            -- A fixed span, not `#gallery.rows:get()`: converting the 331-entry `mantle.folders`
            -- snapshot inside this callback measured over the 2.5 ms budget. Past the end is a no-op.
            gallery.scroll:reveal((tick // 5 * 3) % 56 + 1)
        end
        if tick % 40 == 0 then cal_hidden:set(not cal_hidden:get()) end
    end)

    chain(flip, truthy, 3000, function()
        theme.mode:set(theme.mode:get() == "dark" and "light" or "dark")
    end)

    -- Every 200 ms one phase flips, so each card's state changes every 400 ms. The strip scrolls with phase b.
    chain(fx.on, truthy, 200, function()
        fx_tick = fx_tick + 1
        local phase = fx.phase[fx_tick % 2 + 1]
        phase:set(not phase:get())
        if fx_tick % 2 == 1 then fx.strip:scroll_to(fx_tick % 4 == 1 and 300 or 0) end
    end)

    local function report()
        local c = theme.counters
        log.info(string.format(
            "heavy counters: bar_child=%d bar_color=%d list_item=%d cal_cell=%d gallery_row=%d",
            c.bar_child, c.bar_color, c.list_item, c.cal_cell, c.gallery_row
        ))
        timer(10000, report)
    end
    timer(10000, report)
end
