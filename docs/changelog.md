# Changelog

User-facing changes to the Lua API and the `mantle` CLI. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Each version is tagged `vX.Y.Z`
and published on [GitHub releases](https://github.com/anasgets111/mantle/releases). While the
version is 0.x, a minor release can break the Lua API. A `Breaking` entry needs a config edit.

## Unreleased

## 0.24.2 - 2027-01-02

A game controller left idle could make "Num Lock off" pop up with nobody at the keyboard, even on 0.24.1. Now it no longer does. No config needs an edit.

### Fixed

- **`mantle.keyboard`**: a game controller that also counts as a keyboard, and drops and reconnects while idle, no longer changes `num_lock` by itself. Any keyboard going away could do this ([backend](capabilities/keyboard.md#backend)).

## 0.24.1 - 2027-01-02

With RustDesk installed, a "Num Lock" popup could appear about every hour with nobody near the keyboard. Now it no longer does. No config needs an edit.

### Changed

- **`mantle.keyboard`** no longer tells you to join the `input` group: it lets every program you run read all you type. Lock keys work without it, at most a quarter of a second late. Only on a custom kernel built without `CONFIG_INPUT_LEDS` do they now always read off ([gotchas](capabilities/keyboard.md#gotchas)).

### Fixed

- **`mantle.keyboard`**: plugging in a second keyboard, or a program adding a virtual one as RustDesk does, no longer changes `caps_lock`, `num_lock` or `scroll_lock`. For users in the `input` group, the locks no longer freeze under a key remapper such as kanata ([backend](capabilities/keyboard.md#backend)).

## 0.24.0 - 2027-01-02

**Happy 2027!** Mantle had its first release in October and its 55th on New Year's Eve. The first one of this year is about the bad days.

You lock the screen and walk away. While you are gone the shell's main process crashes, and you come back to a locked screen with no password field. Until now, your way back in was a text console or the power button.

Now the shell restarts itself in about a second, still locked, and your password works. Save a broken config and the old shell runs on as if you hadn't saved. Log in while the login service hangs and your bar comes up anyway.

Two things can need an edit: Lua is now 5.5, and `process.run` and `process.capture` changed for configs that track whether their program is running. Restart the shell after you update, or the old version keeps running.

Thank you for running Mantle, and have a good year.

### Breaking

- **Lua 5.5** replaces 5.4, which gets no more releases ([the VM](guide/runtime.md#the-vm)). Set `runtime.version` to `Lua 5.5` in an existing `.luarc.json`; lua-language-server knows it from 3.16. **Edit** what your config uses:
  - Assigning to a `for` loop's first variable is a syntax error. Copy it to a `local` first.
  - A float turned into text shows up to 17 digits: `0.1 + 0.2` reads `0.30000000000000004`, not `0.3`. Format it, as in `string.format("%.14g", x)`.
  - `math.pow`, `log10`, `atan2`, `cosh`, `sinh` and `tanh` are gone. Write `x ^ y`, `math.log(x, 10)` and `math.atan(y, x)`; build the other three from `math.exp`.
  - `utf8.offset` also returns where the character ends, so `s:sub(utf8.offset(s, n))` gives one character, not the rest of the text. Write `s:sub((utf8.offset(s, n)))`.
  - `<=` on a table no longer falls back to `__lt`. Define `__le`.
  - `collectgarbage("setpause")` and `("setstepmul")` raise. Remove them: Mantle now collects between frames.
- **`process.run`** and `process.capture`: when a save replaces a program, the old one's `on_exit(nil)` or `on_done` now runs after the new `shell.lua` has loaded, not before. **Edit:** if `shell.lua` starts the program as it loads, start it every time, without an `if not running` check, or nothing runs after a save. If the callback clears a flag or a handle, let only the current program clear it ([pattern](guide/processes.md#know-whether-a-program-is-running)).

### Added

- **`mantle.windows`** on niri 26.12: a taskbar or dock can make any window fullscreen or maximize it, with `:set_fullscreen` and `:set_maximized`. On niri both did nothing before ([backends](capabilities/windows.md#backend)).
- **`mantle.privacy`** on niri: your recording indicator lights up for `wf-recorder` and others that capture through the compositor. They are in `screencast_users` ([privacy](capabilities/privacy.md#backend)).

### Changed

- **`mantle check`** finds two mistakes that used to wait for your screen. `battery.time_to_full + 1` fails the check, because that field is absent when there is no estimate, and reading `colr` from a `persistent_table` that declares `color` gets a warning ([what check covers](guide/cli.md#what-check-covers)).
- **`:map`** tells your editor what type it returns, so a mistake in a second `:map` is underlined too ([derived signals](guide/signals.md#derived-signals)).

### Fixed

- **A crash** of the shell's main process no longer leaves you with an empty desktop, or a locked screen with no password field. The shell is back in about a second, still locked if it was. It stops the programs it was running, a screen recording included, then starts those your config starts as it loads. A crash inside a system library can still end it ([after a panic](guide/runtime.md#after-a-panic)).
- **A broken save** leaves the shell on screen fully working until you save one that loads. Before, clocks driven by an `interval` stopped and `mantle call` failed. Nothing the broken config asked for happens: no program starts, no file is written, no setting changes ([reload](guide/runtime.md#evaluation-reload-and-generations)).
- **Starting the shell** no longer waits for logind. With logind stuck, there was no bar and no lock screen for up to 50 seconds. A `loginctl lock-session` sent meanwhile locks once logind answers ([lock](capabilities/lock.md)).
- **D-Bus**: where the system runs dbus-broker, as Arch and Fedora do, another program could end one of the shell's D-Bus connections with a single message. What the shell read there, such as battery or Wi-Fi, stood still until you restarted it ([RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724.html)).
- **`on_drag`**: a card or splitter stays under a fast mouse instead of running ahead of it. Moves that land between two layouts now arrive as one `"move"` at the newest position, and `velocity` still counts them all ([pointer](guide/input.md#pointer)).
- **`geometry`** and `elided`: what sits beside a growing card no longer spends one frame in its old place. If the card's own size is tweened, its readers still wait for the tween to end ([geometry](guide/signals.md#geometry-read-a-nodes-laid-out-rect)).
- **Configs that keep a lot of data in Lua** show a save sooner, and their animations are less likely to skip a frame about a second after a window closes or a config reloads. `__gc` functions of the old version may now run after the new one is on screen ([the VM](guide/runtime.md#the-vm)).
- **Held keys on niri 26.12** repeat in text and password fields again, where a held letter typed once. `on_key` gets the letter in `key.text` on each repeat. On every compositor, pressing Shift or another modifier no longer stops a held key ([key handlers](guide/input.md#key-handlers)).
- **Theme switches on niri 26.12** no longer flash the old colours when you go to a hidden workspace, unless an app takes over a second to restyle ([appearance](capabilities/appearance.md#backend)).
- **The log on niri 26.12** no longer fills with `skipped a niri event` when you turn the touchpad on or off or record the screen.

## 0.23.1 - 2026-12-31

Mistype the password of a new Wi-Fi network, say one letter short of eight, and the shell dropped the Wi-Fi you were on to try it; now it asks again and you stay online. No config needs an edit.

### Fixed

- **`mantle.network`** no longer drops the Wi-Fi you are on for a password that cannot work: an empty one, or one too short or too long. It asks again at once, and `connect_error.message` says what is wrong, such as `"password must be 8 to 63 characters"`, where a saved network gave NetworkManager's raw error text. A new network whose password is rejected is no longer left saved, so the next click asks for the password instead of dropping your connection to retry the wrong one ([network](capabilities/network.md#backend)).
- **`mantle.network`** joins new WPA3-only and WEP networks. Before, a new WPA3-only network always failed, and a new WEP one failed after dropping the Wi-Fi you were on. A new enterprise network, which needs more than a password, did the same; now `connect` fails at once without asking, and `connect_error.message` is `"this network needs more than a password, which is not supported"`. Enterprise networks saved by another tool still join ([network](capabilities/network.md#backend)).

## 0.23.0 - 2026-12-30

Restart the shell halfway through a system update and the update used to vanish: it went on installing, but nothing on screen said so. Now the new shell finds it, follows it to the end and tells you how it went, and only a config that reads a package's `installed_size` needs an edit.

### Breaking

- **`mantle.updates`** no longer gives a package's `installed_size`; `download_size` stays ([updates](capabilities/updates.md#updatecandidate)). **Edit:** remove `installed_size` from your config.

### Added

- **`mantle.updates`** remembers when an install began, in `install_started_at`. An update that took 12 minutes says 12, even if you restarted the shell after 10 ([updates](capabilities/updates.md)).

### Changed

- **`mantle.updates`** gives the same answer on every distro when `pkexec` is missing: `install_exit_code` `127`. On dnf and apt it was an `install_error` ([updates](capabilities/updates.md#gotchas)).

### Fixed

- **`mantle.updates`** no longer loses an install when the shell restarts. Progress, log and result come back, even if it ended while no shell was running, and `install()` joins the running install instead of failing. If you run the shell as a systemd service, set `KillMode=process` or the result is lost ([updates](capabilities/updates.md#backend)).

## 0.22.1 - 2026-12-30

Fixes apps that use PipeWire directly, such as mpv with its PipeWire output, missing from audio mixers. No config needs an edit.

### Fixed

- **`mantle.audio`** lists apps that use PipeWire directly in `apps`, such as `mpv --ao=pipewire`, so a mixer can show them and change their volume. Sandboxed apps that do so stay out ([audio](capabilities/audio.md#appstream)).

## 0.22.0 - 2026-12-30

Emoji take a colour or plain font as the text asks, wheel handlers learn the device and whether scrolling is reversed, windows report the order they were last focused in, and a press can move focus to a field. A config needs an edit if an emoji drawn as an icon should keep the text's colour.

### Breaking

- **Emoji in text** follow Unicode instead of the order of `fonts`: one marked with U+FE0F and one that is an emoji by default, such as ⚡, take a colour font, and one marked with U+FE0E a plain font. ❤, ©, digits and `#` without a marker draw as before ([emoji](nodes/text.md#emoji)). **Edit:** for an icon that should keep the text's `foreground`, delete a hidden U+FE0F or write `"⚡\u{FE0E}"`.

### Added

- **`mantle.windows`** entries have `focus_order`: `1` is the window with focus, or the last one that had it while a launcher holds the keyboard, and `2` the one before ([windows](capabilities/windows.md#switch-to-the-window-used-before)).
- **`on_wheel` and `on_wheel_x`** take a fourth argument, `scroll`: `source` tells a mouse wheel from a touchpad, and `inverted` is `true` under natural scrolling, so a volume control can follow the hand. Hyprland 0.57.2 always reports `inverted = false` ([wheel](guide/input.md#pointer)).

### Changed

- **`focus_target(name):request()`** works from `on_press`, as do `:cut()`, `:copy()`, `:paste()` and `:select_all()`. A config that already calls them there, where they used to be ignored, now sees them take effect ([text fields](guide/input.md#text-fields)).

## 0.21.0 - 2026-12-29

Fixes across the whole engine: a broken save no longer turns auto-lock off, password prompts keep their keys, and the mouse wheel scrolls a full step. A config needs an edit if it packs a scrolling feed to its end, replaces engine globals once, shares one `hover` name between rows, passes `nil` or named keys in `children`, or mixes list items and named keys in an action's table.

### Breaking

- **Scrolling `row`, `column` and `list` packed `"center"` or `"end"`** with `align_h` or `align_v` reach their first items when they overflow, so a feed packed to its `"end"` opens on its oldest item ([alignment](nodes/index.md#alignment)). **Edit:** call `s:reveal(#items)` when an item is added to a feed that should stay on its newest.
- **Globals** of Lua or the engine that a config replaces, such as `text` or `print`, are put back before each reload ([reload](guide/runtime.md#what-survives-a-reload)). **Edit:** replace them on every evaluation, not once behind a guard.
- **`children`** refuses a named key, a single node without the outer braces, and every `nil` before a later child; some of these used to drop widgets silently ([nodes](nodes/index.md)). **Edit:** write `cond and node or rect { visible = false }` for an optional child, and wrap a lone node in `{ }`.
- **Capability actions, `process.detach` options and `mantle call` answers** raise on a table mixing list items and named keys, which used to lose the named ones; a gap is sent as `null` ([rules](guide/scripting.md#jsonencode)). **Edit:** move the list into its own field.
- **`mantle check`** runs `on_change` handlers on states and mapped values, and fails if a handler or the mapped function it watches raises ([coverage](guide/cli.md#what-check-covers)). **Edit:** fix the line it names.
- **`hover(name)`** shared by several nodes of one surface makes them one region: on while the pointer is over any of them, instead of following only the last one. `on_hover` runs once as the pointer enters or leaves the region, no longer for each touching row that shares a name ([hover](guide/input.md#hover)). **Edit:** give each row its own name.

### Changed

- **The mouse wheel** scrolls lists, and the rows of a `multiline` field, 39 px a notch on every compositor that reports notches: about 2.6 times further on those that also send pixels, such as niri and Hyprland. The compositor's scroll factor still multiplies the distance, so lower it if you raised it to make up for short notches. Touchpads scroll as before ([scrolling](guide/input.md#scroll)).

### Fixed

- **A save with an error in `shell.lua`** no longer turns auto-lock off: `mantle.idle` thresholds and `on_change` handlers keep running until the file is fixed, a dimmed screen still comes back, and the named `state`s and globals of the shell still on screen stay as they were. `mantle.rescue:on_change` now hears that failure ([reload](guide/runtime.md#what-survives-a-reload)).
- **`secure_submit` fields** take the keys when they appear, even over a field being typed in, and no longer block a plain field the user picked. While a password is checked, its field keeps the keys until another prompt appears: a retyped one no longer lands in a plain field ([secure fields](guide/input.md#secure-fields)).
- **`on_key`** no longer hears keys typed while a password field is disabled to check what was sent ([secure fields](guide/input.md#secure-fields)).
- **`autofocus` fields** keep their draft when the user moves to a second field, and take the keys back with it once that field goes away or is left with Escape ([text fields](guide/input.md#text-fields)).
- **`focus_target(name):request()`** works from a password field's `on_cancel` and from a click, when the same callback hides the prompt ([text fields](guide/input.md#text-fields)).
- **`set_text`** while a panel first opens is no longer replaced by `initial_text` ([text fields](guide/input.md#text-fields)).
- **Multiline undo** no longer joins text typed before and after Up or Down at the edge row ([text fields](guide/input.md#text-fields)).
- **Holding Tab** keeps moving focus in panels without an `on_key`, up to a password field ([input](guide/input.md)).
- **`mantle input key shift+Tab`** reaches `on_key` as `ISO_Left_Tab`, as the real keys do ([CLI](guide/cli.md)).
- **The mouse cursor** changes shape when what is under a still pointer changes or scrolls ([pointer](guide/input.md#pointer)).
- **Pressing in a nested scroll row** stops the list gliding around it ([input](guide/input.md)).
- **Reload** follows a library folder that is linked in or unlinked, and a folder of `.lua` or `.frag` files that is moved in ([reload](guide/runtime.md#evaluation-reload-and-generations)).
- **`mantle.rescue`** shows and clears at once, and keeps a broken save's error until it is fixed ([rescue](capabilities/index.md#renderer-members)).
- **A monitor plugged in while `shell.lua` has an error** gets working panels ([panel](surfaces/panel.md)).
- **`mantle check`** lists one output in `mantle.screens`, so per-monitor panels are checked, and its sample modes read like real ones, such as `1920x1080@60.000` ([coverage](guide/cli.md#what-check-covers)).
- **The `mantle` command** says why a start failed, takes `-c shell.lua` from the config's own folder, ignores an empty `MANTLE_CONFIG_DIR`, and keeps answering after the clock is set back ([CLI](guide/cli.md)).
- **`mantle log`** shows times in the current time zone and ends quietly when its pager or terminal closes ([logging](guide/runtime.md#output-and-logging)).
- **`log`** prints text cut inside a character instead of raising ([log](guide/scripting.md#log)).
- **`state`** starts over when its declared initial changes from a table to a plain value, and `reset_on_close` and `mantle toggle` go back to the table now declared, unchanged by later edits to it ([signals](guide/signals.md)).
- **`pulse`** counts a change that nothing was reading when it happened, so a flash in a hidden panel no longer plays late ([signals](guide/signals.md)).
- **`on_change`** runs once per change, also when another handler writes the same state ([signals](guide/signals.md)).
- **`geometry(name)`** keeps up when a node resizes twice quickly. In a panel shown on several monitors it holds the rect from the first one that shows the node, where a popup opened without a click hangs, instead of the last one's. A name used in two surfaces follows the first declared, on one monitor too ([geometry](guide/signals.md#geometry-read-a-nodes-laid-out-rect)).
- **`pointer(name)`** keeps working while another value is invalid ([input](guide/input.md#pointer)).
- **`image_status`**: two shown images on one name fail only their own surface instead of freezing the whole shell ([image_status](guide/signals.md#image_status-read-an-images-load)).
- **`persistent_table`** sees outside edits to a symlinked file, also after the link is created or pointed elsewhere while the shell runs ([scripting](guide/scripting.md#persistent_table)).
- **`animate.background`** no longer restarts its fade when a computed gradient is rebuilt with the same content ([details](guide/animation.md#how-a-tween-starts)).
- **`animate` with keyframes** eases from the value on screen when a playing run is swapped for a timed entry or a spring, and no longer jumps back when its `delay` changes ([details](guide/animation.md#how-a-tween-starts)).
- **`animate.effect`** shows a changed `backdrop.mask` at once, even mid-animation ([details](guide/animation.md#what-can-animate)).
- **`animate` on `radius`, `scale`, `translate`, `origin`, `shift`, `offset` or `border_color`** accepts `{}` instead of failing the update ([details](guide/animation.md#what-can-animate)).
- **`animate.width` and `animate.height`** no longer rerun after finishing on a fractional percent such as `"33.3333%"` ([details](guide/animation.md#what-can-animate)).
- **Exit animations in a `list`**: a group inside an item keeps its room until the leaving child is gone, even when something else updates ([animation](guide/animation.md)).
- **`max_height` and `max_width`** hold while children play their exit, and the container keeps its scroll offset ([list](nodes/list.md)).
- **`list`** with `key` and `scroll` no longer goes blank when `visible` hides the rows in view and a later row still shows ([long lists](nodes/list.md#long-scrolling-lists)).
- **`shape`** with several stacked `parts` and a large `melt` no longer disappears or stops taking clicks, and one whose holes cover all of it takes none ([input region](surfaces/index.md#input-region)).
- **`autofocus` and `submits_secure`** given a non-boolean by a signal use their default, and the rest of the surface keeps updating ([runtime](guide/runtime.md)).
- **`exclusive_zone`** takes a whole number computed as a float, such as `124 / 2` ([panel](surfaces/panel.md)).
- **`panel`** refused for its size appears once the size is corrected, without a restart ([panel](surfaces/panel.md)).
- **`hittable`, window `min_size` and `max_size`, and popup moves** take effect at once, not at the next redraw ([surfaces](surfaces/index.md)).
- **`effect.blur` and content shadows** fade out fully around a ring, an overflowing child or shader padding instead of ending in a hard edge ([blurs](guide/paint.md#blurs)).
- **`shadows`** draw nothing for a box closed on either side, though a positive `spread` still gives one of zero width and height a dot, and an inset shadow whose spread closes its hole fills the box ([paint](guide/paint.md)).
- **`border_color`** with transparency paints a square box's corners once, and a border at least twice as thick as the `radius` keeps its round corners ([paint](guide/paint.md)).
- **`effect.backdrop`** no longer leaves a smeared strip when areas next to it repaint ([paint](guide/paint.md)).
- **A box outside the view with `shadows` or an `effect`** keeps the children that still show ([paint](guide/paint.md)).
- **`mantle_sdf`** follows `corner_shape = "scoop"` ([shader effects](guide/paint.md#shader-effects)).
- **`effect.shader` with `input = "desktop"`** shows the desktop behind its new place when its panel slides in or moves ([shader effects](guide/paint.md#shader-effects)).
- **`capture`** (sway and other wlroots compositors) shows an idle output at once, takes a new picture at once when its `region` moves, live or not, and no longer freezes a live `region` preview or refreshes the wrong part. Of two live previews of one output, one can still stay a change behind until that output changes again ([capture](nodes/capture.md)).
- **`image`** turns photos upright by their EXIF orientation, follows a folder link that is pointed elsewhere, and draws an SVG sharp under `"cover"` and `"stretch"`. Thumbnails made by earlier versions are made again once ([image](nodes/image.md)).
- **`icon`** uses a theme's 2x drawings on outputs of that scale ([icon](nodes/icon.md)).
- **`font` and `fonts`** find a font by its short name and by a name with a hyphen, and combined symbols such as keycap emoji find a font that has them ([text](nodes/text.md)).
- **Multiline `textfield`** starts Arabic and Hebrew rows at the field's right edge ([textfield](nodes/textfield.md)).
- **`mantle.workspaces` and `mantle.windows`** (Hyprland 0.57) follow named workspaces, whose ids are now `"name:<name>"`, and no longer mix up two of the same name on different monitors. Windows on them are grouped after the numbered ones ([workspaces](capabilities/workspaces.md)).
- **`set_fullscreen` and `set_maximized`** (Hyprland, mango) called twice quickly end in the state last asked for ([windows](capabilities/windows.md)).
- **`mantle.windows`** (labwc, river, Wayfire) is an empty list, not `nil`, before the first window opens ([windows](capabilities/windows.md)).
- **`mantle.outputs`** applies a scale close to the one still counting down, or to the last one of a screen being turned on ([outputs](capabilities/outputs.md)).
- **`mantle.audio:set_app_target`** keeps an app's device the next time it plays, and `nil` also releases an app moved in pavucontrol ([audio](capabilities/audio.md#backend)).
- **`mantle.audio`** volume, balance and mute work on a card's Pro Audio profile ([audio](capabilities/audio.md#backend)).
- **`mantle.bluetooth`** uses the same adapter on every start, also for the switch, visibility and scanning when there are two, keeps `busy` when an action is repeated, and shows the next pairing code after a mistyped one ([bluetooth](capabilities/bluetooth.md)).
- **`mantle.network`** joins Enhanced Open Wi-Fi without asking for a password, turns ethernet back on with the highest-priority profile, shows no error for a connection you replaced, and no longer counts the secret prompt in a VPN's time limit ([network](capabilities/network.md)).
- **`mantle.folders`** lists a folder on a drive mounted after the shell started, USB drives opened from a file manager included, and follows a symlink that is pointed elsewhere ([folders](capabilities/folders.md)).
- **`mantle.mpris`** updates the queue when songs are added or removed in VLC, keeps the position right when the speed changes, and returns to zero after a stop ([mpris](capabilities/mpris.md)).
- **Notification bodies** accept single-quoted link and image attributes ([notifications](capabilities/notifications.md)).
- **`mantle.tray`** follows icon folder changes and no longer stalls on menus that signal heavily ([tray](capabilities/tray.md)).
- **`mantle.updates`** keeps `aur_error` across a reload. On dnf it accepts the metadata keys a repo's own file names, and dnf and apt get ten minutes for list downloads ([updates](capabilities/updates.md)).
- **`mantle.sysinfo`** leaves `gpu.mem_used` and `gpu.mem_total` `nil` when nvtop 4 reports system memory, and its readings stay on the clock's second after suspend ([sysinfo](capabilities/sysinfo.md)).
- **`mantle.clock`** keeps working after the machine sleeps or its time is corrected while the clock is paused ([clock](capabilities/clock.md)).
- **`mantle.privacy`** sees apps that directly open a camera plugged in after start ([privacy](capabilities/privacy.md)).
- **`mantle.greeter`** clears the last attempt's messages when a login is retried ([greeter](capabilities/greeter.md)).
- **`mantle.android_connect`** drops a phone unpaired while away from `devices`, and `ping` without a message shows "Ping!" ([android_connect](capabilities/android_connect.md)).
- **`mantle.applications`** starts Wine programs whose launcher escapes spaces without quotes ([applications](capabilities/applications.md)).
- **Power menu recipe** logs out of current Hyprland, which refuses the old `dispatch exit` ([power menu](cookbook/power-menu.md)).

## 0.20.1 - 2026-12-28

Fixes desktops started from a Mantle login screen missing their session class, which kept some background services from starting. No config needs an edit.

### Fixed

- **Login screens (`mantle.greeter`)** start every session with `XDG_SESSION_CLASS=user`, which greetd leaves out. Sessions that pass their environment to user services, such as niri's and uwsm's, can now start the ones that need it, such as GNOME's file indexer ([start](capabilities/greeter.md#backend)).

## 0.20.0 - 2026-12-27

Adds login screens written in Lua, and makes input methods such as Chinese and Japanese work in a popup's text fields. No config needs an edit.

### Added

- **Login screens (`mantle.greeter`)** can be written in Lua and run by greetd, in place of a display manager. A config picks the user, answers PAM's password, code and fingerprint prompts, lists the installed desktops and starts one, and it can share its design or theme with the lock screen. Passwords never reach Lua, and Mantle refuses to start a login screen that anyone but root can edit ([greeter](capabilities/greeter.md), [recipe and setup](cookbook/login-screen.md)).

### Fixed

- **Input methods in a popup's `textfield`** work while the panel or window under it holds the keyboard, so Chinese, Japanese and other composed text can be typed there, with the candidate window at the caret. They stay off while a `secure_submit` field shows on that panel or window or on any of its popups ([textfield](nodes/textfield.md)).
- **Moving focus between a surface and its popups** with Tab no longer leaves the old caret and focus outline on the surface it left.

## 0.19.1 - 2026-12-26

Fixes notification buttons and replies that stopped working from the history once the popup timed out, and lets a clicked notification bring its app to the front. No config needs an edit; on Hyprland, raising the app needs `misc:focus_on_activate` in its own settings.

### Added

- **Clicking a notification (`mantle.notifications`)** can bring its app to the front: `invoke_action` from a click or key press passes the app permission to raise its window. The compositor decides whether to focus it, and on Hyprland that needs `misc:focus_on_activate` ([details](capabilities/notifications.md#backend)).

### Changed

- **Notification buttons (`mantle.notifications`)** go away when the app that sent them quits, since nothing would answer: `actions` empties, and `has_default_action` and `has_reply` turn false. A script must stay running to offer actions, as `notify-send -A` does ([details](capabilities/notifications.md#backend)).

### Fixed

- **Notification history (`mantle.notifications`)** keeps actions and replies working after a popup times out, as long as the app is still running. The app is now told a notification closed only when it leaves the history or the shell stops, so `notify-send --wait` or `-A` without `-t` also waits until then ([details](capabilities/notifications.md#backend)).

## 0.19.0 - 2026-12-26

Fixes undo in text fields, stuck drags after a mouse is unplugged, and settings, windows and prompts that went wrong after a slow answer or a crash. Breaking for configs that pass `session_process` a list with a hole in it, or `configure` a misspelled key: both now raise an error naming the mistake.

### Breaking

- **`session_process`'s `start`** raises on a hole or a named key in `args`, as `process.run` does. It used to drop every argument after a `nil` and start the program anyway ([session_process](guide/processes.md#session_process)). **Edit:** build `args` without `nil`.
- **`configure` on `mantle.clock`, `mantle.sysinfo` and `mantle.updates`** raises on a key it does not know. A misspelled one used to be ignored, so the setting never applied ([updates](capabilities/updates.md)). **Edit:** correct or remove the key the error names.

### Fixed

- **Undo in a `textfield`** takes back a whole run of typing. Each press of Shift used to start a new undo step, so Ctrl+Z after `Hello World` only removed `World` ([keys](guide/input.md#text-fields)).
- **Unplugging a mouse** while it drags or hovers ends the drag (`on_drag` gets its `"end"`) and the hover, even when the compositor sends no leave first. It also stops selecting text in a `textfield`.
- **Screen settings** saved after a crash or a full disk cut the previous save short are restored on the next start. They used to be lost.
- **Update sizes (`mantle.updates`, Debian and Ubuntu)** are right for a package installed for two architectures, such as `libc6` and `libc6:i386`. Both used to show the same size ([updates](capabilities/updates.md)).
- **`mantle.mpris:playlists_get`** keeps the page it asked for when the player reports a playlist change at the same moment. The previous page could replace it.
- **`mantle.windows`** stays empty for the run when its connection takes over 5 seconds, as the log says. Windows used to appear later with actions that did nothing.
- **Polkit prompts (`mantle.polkit`)** ask you to try again when a second factor takes too long, as the lock screen does. They used to say PAM could not start.
- **`shadow`** is blurred again on the next repaint after a moment when the GPU could not blur it. It used to keep hard edges until something in the node changed ([shadows](guide/paint.md#shadows)).
- **`mantle.applications`** notices an app installed into a folder created while the shell was starting. The app used to stay missing until something else changed ([applications](capabilities/applications.md)).
- **`mantle check`** accepts a config that paints with `mantle.appearance`'s `accent`, whose sample value was a word instead of a colour. When an `on_change` handler raises on the sample data, it also reports the errors it found before that ([check](guide/cli.md#what-check-covers)).

## 0.18.3 - 2026-12-25

Fixes clicks lost on niri while a panel holds the keyboard and fingerprint unlock that stayed off after a suspend, and adds captive portal detection, full-length animation reversals and palettes from SVGs and app icons. No config needs an edit.

### Added

- **Captive portals (`mantle.network`).** `connectivity` is `"portal"` when a login page stands between you and the internet, where `connected` only says there is a default route. `check_connectivity()` asks again after the login, and `connectivity_check` is `false` when NetworkManager is not checking, so `"full"` is only a guess. See [captive portals](capabilities/network.md#send-the-user-to-a-captive-portal).
- **`palette.quantize`** reads SVG files, and app icons by name with `{ icon = "firefox" }` or a list of fallbacks ([details](guide/scripting.md#palettequantize)).
- **`reversal = "full"` in an `animate` entry** makes an animation that turns back midway take its whole `duration`. The default, `"shortened"`, is what it did before: less ground to cover, less time ([details](guide/animation.md#reversals)).

### Changed

- **Notification bodies (`mantle.notifications`)** keep 4096 bytes instead of 512, and end early only when their styling passes 32 KiB. A cut no longer leaves half a tag on screen, and one app's huge body can no longer stop the feed from updating. Images and sounds whose path is over 1024 bytes are ignored ([details](capabilities/notifications.md#backend)).

### Fixed

- **Clicks on a bar (niri)** are no longer lost while a panel with `keyboard_interactivity = "on_demand"` has the keyboard, so a second click on the button that opened the panel closes it ([panel](surfaces/panel.md)).
- **Fingerprint unlock (`mantle.lock`)** comes back after a suspend. A scan running as the system went to sleep could leave the reader stuck, and fingerprint stayed off. If the reader is not ready on waking, the lock tries again by itself up to 3 times over about 40 seconds. Tested with a simulated reader, not yet a physical one ([details](capabilities/lock.md#backend)).

## 0.18.2 - 2026-12-25

Fixes a crash when the compositor falls behind, and features that stayed off or out of date after one slow or refused answer. No config needs an edit.

### Fixed

- **The shell no longer quits when the compositor falls behind.** A burst of updates, such as many rotated nodes animating at once, could end it with `there is no compositor to talk to` while the compositor was still running. It now waits and carries on. Anything drawn past the edge of its surface also costs less: its input and blur areas stop at that edge.
- **Lock before suspend** works again after the system once refused to let the shell delay a suspend. Every later suspend used to go ahead without waiting for the lock.
- **Idle timers (`mantle.idle`)** start even when the compositor takes over 5 seconds to answer at startup. They used to stay off until the shell restarted, auto-lock included.
- **`persistent_table`** saves at most 2 seconds after a change, and when the shell exits. A value that kept changing was never saved, and the last second of changes was lost.
- **Notifications** arrive once another notification daemon exits. If one was running first, the shell got none until it restarted.
- **Workspaces, windows and keyboard layout (Hyprland, Sway)** no longer go empty or stay out of date after one slow reply from the compositor.
- **Wired and Wi-Fi addresses (`mantle.network`)** update when the IPv4 address or DNS servers arrive after the connection is up, or change on renewal.
- **Live `capture`s and `input = "desktop"` shaders** start again after the screen was off. They could stay frozen until a monitor was plugged in or out.
- **Animations nobody sees** cost less. At `opacity = 0`, animated images and live `capture`s pause, and endless animations that leave the layout alone, such as `rotate` or `translate`, no longer wake the shell every frame. On a dark screen or a covered surface, animated images and `input = "desktop"` shaders stop or slow down with the frames the compositor asks for; Hyprland still asks for them from wallpapers behind a fullscreen window.

## 0.18.1 - 2026-12-24

Fixes AUR updates that stopped to ask for a second password when they ran past 5 minutes. No config needs an edit.

### Fixed

- **AUR updates (`mantle.updates` with `aur = true`)** ask for your password once, however long they take. The Arch package installs the polkit rule this needs; from the tarball, [copy it](guide/installation.md#system-files). Until the update ends, code in the AUR packages it builds can run as root without asking ([details](capabilities/updates.md#backend)).

## 0.18.0 - 2026-12-24

Adds touchscreen input, dragging out of the shell, screen settings (`mantle.outputs`), and window previews on sway, mango and niri.

Breaking for configs that parse window ids or pass them to `swaymsg` or `mmsg`, show window previews on the lock screen, match Alt, Super or Ctrl chords on `key.text`, taper a dashed `path`, or rely on hover for touch on sway or mango.

### Breaking

- **Window ids (sway, mango, labwc, river).** On sway and mango, a window that was `"12"` is now `"12:<capture id>"`, or `"12:"` if it cannot be previewed. That goes for `id` in `mantle.windows` and `window_id` in `mantle.workspaces`. On labwc, river and others without their own backend, `"3"` is now `"wlr3:"`. Comparing ids and passing them to `mantle.windows` actions works as before. **Edit:** `swaymsg` and `mmsg` still want the bare number, so give them `window.id:match("^%d+")` instead of `window.id`, and do the same wherever you parse a sway or mango id. On labwc and river, stop parsing it. It is not a number and it never loved you.
- **Window previews while locked.** `capture { window = id }` draws nothing from the moment the shell asks for the session lock until the unlock, on every surface and compositor. No setting restores it. The person behind you has seen enough of your tabs. Capturing a whole output still works ([details](nodes/capture.md#while-the-session-is-locked)). **Edit:** take window previews off your `lock`.
- **`key.text` in chords.** In `on_key` and `on_key_release`, `text` is `nil` for a key pressed with Alt or Super, and for Ctrl with a digit or punctuation. Other Ctrl chords already did this. **Edit:** match the [key name](guide/input.md#key-handlers), so `key.text == "q"` becomes `key.name == "q"` and `key.text == ","` becomes `key.name == "comma"`.
- **Hover by touch (sway, mango).** A finger used to move the pointer on these two, so touching a node also hovered it. `hover`, `on_hover` and `pointer(name)` do not see fingers any more. **Edit:** give whatever shows only on hover an `on_click` too.
- **Dashed strokes with a taper.** On a `path` with `stroke_dash` and `taper_start` or `taper_end`, every dash used to taper on its own. The taper now runs once along the whole stroke, and the dashes are cut from it ([details](nodes/path.md)). **Edit:** to keep every dash at full width, remove the tapers. No setting restores the old look.

### Added

- **Touchscreens.** A tap is a left click. Hold still for 500 ms and lift, and it is a right click. Move 8 px and the finger scrolls the `scroll` container under it, or drags if there is nothing to scroll that way. One finger counts at a time. On Hyprland and niri a finger did nothing before; on sway and mango it could not scroll. See [touch](guide/input.md#pointer).
- **`mantle.outputs`** lists every connected screen and sets its mode, scale and on or off state on niri, Hyprland, sway, mango and other compositors with `zwlr_output_manager_v1`. A `set` goes back after 15 seconds, or at once with `revert`, so 640x480 is a phase, not a lifestyle. `keep` makes it stick, saved to the file [`outputs_file`](guide/scripting.md#outputs_file) names and applied again at every start. `power_all(on)` blanks or lights every enabled screen, and `power(name, on)` just one, except on niri, where it does nothing. See [outputs](capabilities/outputs.md).
- **`on_drag_out`** on any node drags files, links or text into another app, with the node's own picture under the pointer. A finger can start one too, but sway 1.12 cannot drop it. See [dragging out](guide/input.md#dragging-out).
- **Window previews (sway, mango, niri).** [`capture { window = id }`](nodes/capture.md) already worked on Hyprland. It now works on sway from 1.12, mango from 0.17 and niri from the release after 26.04, including for windows on hidden workspaces.
- **`mask_slots`** on a `secure_submit` `textfield` replaces the row of dots with your own nodes, one per typed character, with a fade and a cursor. Your functions run for every slot whatever was typed, so Lua never learns how long the password is. It has asked. See [mask slots](nodes/textfield.md#mask-slots).
- **`mantle.windows`** reports each window's `pid` and has `set_floating(id, floating)`, both on niri, Hyprland, sway and mango. niri also gets `column` and `tile`, which say where a window sits in the scrolling layout, and `move_to_index(id, index)`, which moves its whole column and focuses the window. See [windows](capabilities/windows.md).
- **`mantle.workspaces` (niri, mango).** `set_overview(open)` opens or closes the overview on both. `move_to_index(id, index)` reorders workspaces on niri. See [workspaces](capabilities/workspaces.md#reorder-workspaces-and-open-the-overview).
- **`on_wheel_x`** on any node hears horizontal scrolling, so two fingers sideways on a touchpad can dismiss a notification. `on_wheel` still hears only vertical. See [pointer input](guide/input.md#pointer).
- **`inhibit_shortcuts`** on a `panel` or `window` lets a keybind recorder hear keys the compositor binds. Give the recorder a cancel button and a timeout: one that holds the keyboard and ignores Escape locks the user out of every other window, and mango has no way out of its own. See [compositor shortcuts](guide/input.md#compositor-shortcuts).
- **`icon_theme("Papirus")`** in `shell.lua` sets an icon theme for the shell alone. Names it lacks come from the desktop's theme. See [`icon_theme`](guide/scripting.md#icon_theme).
- **Fallback icons.** An `icon`'s `name` takes a list and draws the first entry that resolves. A reload looks every icon up again, so it finds newly installed ones. See [fallback names](nodes/icon.md#fallback-names).
- **`mantle.keyboard`** reports the active layout's code (`active_layout_code`, `"us"`) and short name (`active_layout_short`, `"en"`), and every configured layout on `layouts`, which is `nil` on mango. The short name is `nil` when xkeyboard-config has none. So is the code when the layout is not listed there or shares its name with another, except on Hyprland, which reports the code itself. See [keyboard](capabilities/keyboard.md).

### Changed

- **`capture`** averages each frame down to the size it is shown at. Text in a small preview of a large window used to break up, and now stays legible. See [capture](nodes/capture.md).
- **Memory (Mesa drivers).** The `mantle-renderer` process settles 5.8 MB lower: from 39.9 to 34.1 MB on a heavy test config, and from 25.6 to 19.8 MB with one panel. That is four floppy disks. Spend them wisely. A still wallpaper on a `background` panel also gives back GPU memory five seconds after it last painted.
- **`mantle.updates` package lists (pacman, apt)** are kept in `~/.cache/mantle`. They were in `$XDG_RUNTIME_DIR`, which is memory (about 10 MB of it on Arch) and is emptied at logout, so the first check after every login downloaded them all again.
- **Tab with Alt or Super** held, with or without Shift, reaches `on_key` instead of moving control focus, as Ctrl+Tab already did.
- **`on_drop` and `drop_hover`** work on a seat with a pointer and no keyboard.
- **`palette.quantize`** uses any cached thumbnail that covers `rescale` instead of decoding the whole image. Its colours can shift slightly. If anyone asks, you chose that beige.
- **An `icon` with a relative path** as its `name` still draws nothing, but now it complains about it in the log.

### Fixed

- **Locking on suspend.** A suspend could leave the session unlocked if another surface, such as the bar, had updated after the lock surface last did. `mantle.lock:lock()`, idle locks and `loginctl lock-session` were not affected.
- **Typing with Alt or Super.** Super+Q could type a `q` into a focused `textfield`, password fields included. Nobody's password was wrong. It was just haunted. Character keys held with Alt or Super now type nothing, even if Ctrl, Alt or Super is let go before the key, and a plain field passes them to `on_key`. AltGr and compose sequences still type.
- **`mantle.idle`** stayed `nil` until one of its methods was called, so `visible = mantle.idle` or `computed({ mantle.idle }, fn)` alone never updated. Binding it is now enough. In its defence, look at the name.
- **`mantle.idle.inhibited`** returns to `false` when the last threshold is cancelled while an app holds idle off through the compositor.
- **Scrolling** jumped back when fingers lifted from a touchpad, if Lua read the scroll offset. It stays put.
- **Blank `capture` previews.** Several captures show at once, where one could stay blank because the others had filled the texture budget. One with `live = false` draws its picture when the GPU refuses the shared buffer.
- **`capture` (sway on NVIDIA)** draws without a GPU buffer under sway's default renderer, instead of staying blank. Where a compositor offers no format the engine can read, the log says so.
- **`capture` on a closed surface** stops with the surface, instead of running until another one repaints. It has been told that filming a closed window is weird.
- **`mantle.workspaces` (Hyprland)** follows a workspace whose id `hl.workspace.change_id` changes, instead of keeping the old id until another workspace or window event.
- **`mantle.sysinfo.gpu`** reads `nvtop` 4. It was `nil` with that version on machines without `nvidia-smi`.
- **`mantle.updates`** counts install steps when `pacman.conf` sets `VerbosePkgLists`, where it used to sit at 0 of 0, technically the fastest update ever shipped. A check that times out cleans up its partial downloads and its `faked` process, and the next check removes older leftovers.
- **Emoji** in a `text` or `textfield` fade with `opacity`. They used to stay fully opaque while the letters around them faded, like a Cheshire cat, but it is 🍆.
- **`path` strokes.** A tapered stroke draws no specks beside a curve cut by `trim_start`, `trim_end` or `stroke_dash`. A `"round"` or `"square"` `stroke_cap` is drawn when a trim or a dash ends on a vertex. A closed path stays joined across its start under `trim_axis = "x"`, and a dash across the start of a circle shows no seam.

## 0.17.2 - 2026-12-20

- Fixed: a `list` whose `key` returns a duplicate or a non-string no longer stops every node on its surface from updating. At startup or in a live update, that list drops `key`, so its items match by position, and sets `mantle.rescue` until the key is fixed. `mantle check` and reloads still refuse it.
- Fixed: an `images` entry of a `shader`, `effect.shader` or `transition.shader` decodes on a worker instead of in the frame that first draws it, so switching to a large file no longer freezes every surface (an 8K JPEG stalled the shell for 250 to 300 ms). Until it lands the sampler keeps its previous file, or reads transparent black with `name_size` of `vec2(1.0)` when it has none.

## 0.17.1 - 2026-12-17

- Fixed: `mantle.updates` checks on Arch work with a repo that requires signed databases (`SigLevel = Required`). Before, every check failed with `missing required signature`, and the package list stayed stale.
- Fixed: `mantle.updates`' `install_log` no longer carries yay's colour escape codes; installs run with `--color never`.
- Changed: with `aur = true`, `mantle.updates` asks the AUR helper (`paru -Qua` or `yay -Qua`) for AUR upgrades, so the helper's own settings apply: its ignore list, and development (`-git`) packages when its devel check is on.
- Changed: on Arch, `mantle.updates` checks run `checkupdates`, so they need `pacman-contrib` and `fakeroot` installed. The `mantle-bin` package now depends on both. Without them, `check_error` says so.

## 0.17.0 - 2026-12-15

- Added: `mantle.network` reports each Wi-Fi interface's NetworkManager state on `wifi_devices[].state` (`"prepare"`, `"config"`, `"need_auth"`, `"ip_config"`, `"ip_check"` and `"secondaries"` while connecting; also `"unavailable"`, `"disconnected"`, `"activated"`, `"deactivating"`, `"failed"` and `"unknown"`), covering autoconnect, roams and activations started outside the shell.
- Added: `mantle.sysinfo` reports what `temp_cores` measures on `temp_source`: `"core"` (one entry per core), `"ccd"` (one per AMD core die, so a 12-core Ryzen 5900X lists 2), `"package"` (one reading for the whole CPU) or `"acpi"` (the ACPI thermal zone). `nil` when `temp_cores` is empty.
- Added: `mantle.battery` reports `charge_threshold` (`supported`, `enabled`, `start`, `end`) from the system battery, or `nil` when UPower does not expose threshold properties, and `mantle.battery:enable_charge_threshold(enabled)` toggles it through UPower.
- Added: `mantle.sysinfo` reports each disk's `read_bytes_sec`, `write_bytes_sec` and `busy_percent` from `/proc/diskstats`, read every `io_interval` seconds (`0`, the default, stops them). They fill only disks `disk_interval` has listed.
- Added: `mantle.network` lists the DNS servers each device uses, IPv4 then IPv6, on `wifi_devices[].dns` and `ethernet_dns`, including servers from DHCP or router advertisements. Empty when the device has none or is not activated.
- Added: `mantle.sysinfo` gives each mounted partition a `label`: its filesystem label, else its partition label, `nil` when it has neither. Btrfs subvolumes mounted from one partition share it.
- Fixed: a `geometry(name)` signal reads zero again once its node is removed, instead of keeping the removed node's rect until a new node under that name is laid out. A hidden node still keeps its last rect.
- Fixed: a `delay` that nothing reads, such as one read only from Lua or bound to a node that is unmounted, sees each change of its source when it happens. Its hold counts from the change, and a change that came and went while it was unread is no longer missed.
- Fixed: `on_drag`'s `pointer` stays in the node's own box when the node is hidden or removed mid-drag, measured against the last box it had, instead of switching to surface coordinates.
- Added: `mantle.applications` exposes each entry's `Categories=` list on `entries[].categories`, split on `;` in declared order and empty without the key.
- Fixed: shader `images` entries over 2048 px downscale to 2048 px on their longer side instead of their shorter side.
- Changed: `text` inside a box whose `rotate` or `scale` animates no longer allocates a new texture each frame. An effects window of 36 animating cards uses 47.8% of a CPU core instead of 52.2%.
- Changed: a box that reads what is under it (`effect.backdrop`, a `blend`, an `effect.shader` with a backdrop or desktop input) uses less CPU per frame. That effects window uses 46.9% of a core instead of 48.0% in its own A/B.
- Changed: a background drawn by a full-size first child of a `rect`, under the content, now saves as much CPU as a `background` on the content's own parent: the input region no longer traces each rotated or shaped box in front of it every frame. The effects window above, built that way, uses 47.4% of a core instead of 51.6%.
- Changed: an animated `width`, `height`, `padding` or other layout property inside a box whose `width` and `height` are both numbers, and not stretched by its parent, lays out only that box each frame, not the whole surface, unless something outside such a box animates its layout too, the box moves or leaves, or it is inside a `scroll` or a `list`. A 300-row window with one animating progress bar spends 36 µs a frame on it instead of 190 µs, timed headless; the effects window, where eight such boxes animate, uses 46.4% of a core instead of 47.4%.
- Changed: a box whose `background` or `border_color` is a gradient of more than two stops, or of two not at 0 and 1, is drawn once and reused from its second unchanged frame while it sits on whole pixels and is not rotated or scaled, instead of rebuilding the gradient every frame. Such a box may differ from before by up to two colour steps. The effects window uses 43.7% of a core instead of 46.6%.
- Changed: Home and End in a single-line plain `textfield` (and Ctrl+Home and Ctrl+End in a `multiline` one) pass up to `on_key` when the caret is already at that end with nothing selected and Shift up.

## 0.16.3 - 2026-11-29

6 fixes. No breaking changes.

- Fixed: rotating `text` inside a rounded `clip` uses as little CPU as before 0.16.0.
- Fixed: rotating a box whose `shape` has no holes uses as little CPU as before 0.16.0.
- Fixed: a window paints its first frame at the size the compositor gave it, and a focus change alone no longer repaints it.
- Fixed: windows with many rounded clips or effects open with less stutter on NVIDIA.
- Fixed: a large GIF shows its first frame while the rest of the animation decodes in the background, and costs less to paint each frame while it plays.
- Fixed: several animating windows together use less CPU per frame while a GIF plays.

## 0.16.2 - 2026-11-28

9 fixes and 1 addition. No breaking changes.

- Fixed: the screen stays locked when a fingerprint or password check finishes as the machine goes to sleep.
- Fixed: a notification whose `replaces_id` names another app's notification arrives as a new one instead of overwriting it.
- Fixed: tray items keep their name and icons if the app fails to answer a property refresh.
- Fixed: a tray icon goes away when its app releases the bus name it registered under but stays connected, as Qt's `QSystemTrayIcon::hide()` does.
- Fixed: a grid of more than 64 `image` nodes with `async` or SVG sources no longer keeps a CPU core busy while it loads.
- Fixed: `mantle set` and `mantle toggle` can update named state declared in per-output children as soon as the shell starts.
- Fixed: clicking Pair, Connect or Disconnect again while a Bluetooth device is pairing leaves its pairing prompt open.
- Fixed: `mantle` commands can connect again after a temporary control socket error clears.
- Fixed: a polkit password typed for a request that was cancelled or replaced, or before you switched identity, is dropped instead of approving the next request.
- Added: `mantle.polkit.request_id`, the open polkit request's id. It changes with each request and identity switch.

## 0.16.1 - 2026-11-27

1 fix and 7 changes. No breaking changes.

### Performance

- Changed: full-screen solid background panels present a 1×1 buffer on compositors that offer `wp_single_pixel_buffer_manager_v1` (Hyprland, not niri): about 32 MiB less GPU memory per 3440×1440 panel.
- Changed: many `effect.backdrop` boxes repaint about 15% faster: 96 blurred tiles take 6.0 ms per frame, down from 7.1.
- Changed: animated `effect.blur` tweens reuse their blur sources and pooled targets instead of reallocating them every frame, 18 MiB less GPU memory in a 96-tile tween.
- Changed: a gradient `mask` over a single solid box draws in one pass, and stable masked subtrees are cached across transform-only animations.
- Changed: animation ticks keep unchanged subtrees, and `width` and `height` tweens re-read only their geometry.
- Changed: rotated children inside a solid, unclipped parent no longer add input-region work.
- Changed: the image cache keeps up to 384 decoded images, up from 128, so large thumbnail galleries stop re-decoding.
- Fixed: content shadows over animated subtrees no longer keep superseded offscreen images for the life of the window: 9 MiB less GPU memory with 24 shadowed tiles on NVIDIA.

## 0.16.0 - 2026-11-26

17 fixes, 1 change and 11 additions. No breaking changes.

### Shapes, paths and paint

- Added: a box `shape` takes up to 41 holes: closed contours after the outer contour whose `M` sets `hole = true`. Fill, border, shadows, clip, hit testing, `compositor_blur` and `mantle_sdf` leave the union of the holes empty, overlaps and cuts past the outer edge included, and `ring` strokes each hole's rim. Shaders reading `mantle_shape` directly see each closed loop followed by `(1e9, 1e9)` when more than one loop remains; skip any edge touching that sentinel. A hole that only notches the outer edge leaves one loop and no sentinel.
- Added: `path` takes `stroke_dash`, a list of dash and gap lengths in px, and `stroke_dash_offset`, which tweens. Dashes stay anchored on the path under `trim_start` and `trim_end`.
- Added: boxes take `border_dash` and `border_dash_offset`, running the same dash pattern around any radius, corner shape, `shape`, per-edge widths and per-edge colours.
- Added: `path` takes `taper_start` and `taper_end`, lengths in px over which each open stroke end narrows to one physical pixel. Both follow `trim_start`/`trim_end` and animate.
- Added: `image { fit = "tile" }` repeats a picture from the box's top-left corner at one image pixel per logical px for textures over boxes of any size. `capture.fit` refuses `"tile"`.
- Fixed: `mantle_sdf` on a melted `shape` follows every island and hole within the 256-point, 42-loop budget instead of only the largest outline.
- Fixed: a node with `effect` (blur, shader, colour filter, `blend` or content shadow) under a `scale`, `rotate` or `translate` ancestor maps its bounds through the ancestor transform instead of clipping early to the untransformed surface rect.
- Fixed: keyframes and tweens on `effect` no longer restart on unrelated passes when `effect.shader` shares a `params` or `images` table across frames or passes, or after a tween finishes without an explicit `progress`.

### Text and fonts

- Added: `fonts { files = { "fonts/Caveat.ttf" }, "Caveat" }` registers font files shipped with the config, resolving relative paths against the config directory. Those files win over installed copies of the same family in the chain and in `text.font`; list every weight and style file you use. `mantle check` measures text with them and warns on unreadable files.
- Added: `strikethrough = true` on a `text` content run draws a line through the run in its colour across wrapped lines.
- Fixed: a `text` that fits its width no longer clips sideways glyph ink past its box, so italic and script endings (such as Caveat's "d") paint whole without right `padding`. Text wider than its box still clips at the box width, and `textfield` lines still clip at the field width.
- Fixed: underlines, links and `textfield` selections inside a ligature (such as the `i` of `fi`) cover that letter's share of the ligature. Before, the underline and selection drew nothing there and the link missed clicks.
- Fixed: a `textfield` caret stops inside ligatures (such as `fi` or `لا`) when stepping or clicking, matching the selection highlight instead of jumping past the whole ligature.

### Layout, input and popups

- Added: `column_span` and `row_span` (integers `[1, 256]`, default `1`) let a child of a `homogeneous` `row` or `column` span multiple slots across columns, rows or both when wrapped.
- Fixed: a `homogeneous` `column` applies each child's `align_h` horizontally and lets `height = "fill"` fill its vertical slot instead of treating `align_h` as vertical alignment.
- Fixed: transparent containers (`rect`, `row`, `column` or `list` with no `background`, `border_width`, `effect.backdrop`, `hittable = true` or input property), unpainted `path` nodes and bare `shader` nodes pass pointer hits through empty space to siblings beneath them, such as a click-outside catcher.
- Fixed: content-sized popups opened from a panel measure against that panel's output size.
- Fixed: pressing another shell surface, such as a bar, modal or desktop, dismisses a grabbing popup on niri and Hyprland, where only pressing another app used to dismiss it. `on_dismiss` runs and the press reaches its target, except on the popup's own opener (`anchor_rect`), which only closes the popup.
- Fixed: opening a grabbing popup while another is open closes the existing popup and runs its `on_dismiss` first, instead of ending the shell on niri with "xdg_popup was not created on the topmost popup".
- Fixed: the type stubs read `Rect` fields as numbers, accept a `geometry` rect as `anchor_rect`, and type `os.date` as `string` except for `"*t"` and `"!*t"`, stopping false lua-language-server errors on `rect.width` math and `os.date("%H:%M"):gsub(...)`.

### Capabilities

- Added: `mantle.network_profiles` lists saved NetworkManager profiles with their IP method, addresses, gateway, DNS servers, search domains, autoconnect, metered flag and active state. `mantle.network:update_profile(uuid, edit)` updates only the fields `edit` names and saves the profile (NetworkManager 1.44+); `reapply_profile`, `activate_profile`, `deactivate_profile` and `delete_profile` act on a profile by UUID and report failures in `network_profiles.error`.
- Added: `mantle.applications` resolves localized `Name`, `GenericName`, `Comment`, `Keywords` and `Icon` from `LC_ALL`/`LC_MESSAGES`/`LANG` (`ll_CC@mod`, `ll_CC`, `ll@mod`, `ll`, bare). It also exposes `Exec`-backed `[Desktop Action ...]` items on `entries[].actions` (`key`, `name`, `icon`) and adds `mantle.applications:launch_action(id, action, opts?)`.
- Added: `mantle.applications.badges` exposes live Unity `LauncherEntry` state keyed by desktop id (`count`, `count_visible`, `progress`, `progress_visible`, `urgent`). Entries drop when their D-Bus sender disconnects.
- Changed: `mantle.network.vpn_error` carries NetworkManager's refusal reason instead of `"connection failed"`.
- Fixed: `mantle.network`'s `vpns` and the saved mark on `available_networks` follow external profile edits, such as renames via `nmcli`, instead of holding stale values until a profile is added or removed.
- Fixed: retyping a Wi-Fi key with `mantle.network:connect` preserves the saved profile's DNS-over-TLS servers instead of dropping them.
- Fixed: the polkit authentication agent registers via logind's `auto` session when `$XDG_SESSION_ID` is unset, such as when started from a terminal, script or `systemd-run`, so `pkexec` finds the agent.
- Fixed: `mantle.notifications:set_sound(urgency, "")` clears that urgency tier's configured sound (sender `sound-file` hints still play) instead of raising as a relative path.
- Fixed: `mantle.updates:install()` coalesces install log-line pushes to 100 ms instead of sending a full snapshot per output line, preventing renderer stalls during verbose package installs.

## 0.15.0 - 2026-11-22

17 fixes, 8 changes, 3 additions and 3 breaking changes. Read Breaking first; each entry names the edit.

### Breaking

- Breaking: a surface `id`, `output`, `namespace`, `parent`, `title` or `app_id` containing a NUL byte or longer than 1024 bytes is refused as a config error, which `mantle check` reports. A signal-bound `title` or `app_id` that does reads its default instead, logged to `mantle log` and `mantle.rescue`. A NUL used to end the shell, and a window title past about 4 KiB stopped it until restarted. Strip NUL bytes and shorten a longer name.
- Breaking: an SVG with a DTD fails to load if an entity's value holds `&`, `%` or `<`, or if it declares more than 32 entities per 8 MiB of file (256 in a 1 MiB file); plain-text entities such as the namespace and style names Illustrator declares still load. Counting each `&` as the longest entity value, the file must stay under 8 MiB, and the SVGs it embeds under a separate 8 MiB they share. In a file with a DTD, the text `<!ENTITY` anywhere, even in a comment, is checked as a declaration. Such entities could expand a small file without bound, running the shell out of memory, or stall it for seconds. Export the SVG without entities, or with them expanded, to load it.
- Breaking: `process.run`, `process.capture` and `process.detach` raise when `args` has a `nil` before its last entry, or a named key, and name the entry. `{ "-u", urgency, title }` with `urgency` nil used to run the command with only `-u`, silently dropping the rest. Give the value a default (`urgency or "normal"`) or leave it out of the list.

### Lock

- Fixed: a lock asked for while the shell is starting or replacing a crashed Renderer, such as `loginctl lock-session` or `mantle.lock:lock()`, locks once the new Renderer has loaded its config; it was lost, leaving the session unlocked. A Renderer that crashes while taking, holding or animating out the lock may leave the compositor locked, so its replacement asks for the lock again, and a correct password typed as it crashed no longer unlocks the replacement. A takeover the compositor refuses is retried after 1 s, doubling to 30 s. A shell restarted while a lock was being taken, or unable to read its lock record, locks again, since the compositor may still hold the lock. A lock asked for while the compositor was ending the current one is no longer dropped.
- Changed: `mantle.lock:lock()`, `loginctl lock-session` or a suspend during the unlock animation keeps the session locked: `mantle.lock.unlocking` turns back to `false` and the password prompt returns. The session used to unlock anyway, and a suspend then locked it again.
- Fixed: a suspend before the shell has loaded its config waits up to 3 s for the lock screen; it went ahead unlocked.
- Fixed: a Renderer that hangs while a lock or a suspend waits on it, before saying whether its config can lock (20 s), taking the lock (10 s) or releasing it (5 s), is restarted, as is one that can no longer be sent a lock, and its replacement asks for the lock again. Every later lock and unlock used to wait on it forever.

### Surfaces and input

- Added: shell surfaces take drops from other apps. `on_drop(drop)` receives the dropped files as absolute paths (`drop.files`), every URI (`drop.uris`) or plain text (`drop.text`), and `drop_hover = drop_hover(name)` is `true` while a drag is over a node.
- Fixed: Escape in a `textfield` with `on_cancel` (or `escape = "blur"`) leaves the field until its surface next gets the keyboard, its panel's `keyboard_interactivity` turns on, or the field hides and shows again. On an `on_demand` panel its `autofocus` used to take the keys straight back and call `on_change` with the seed text again. `focused(name)` now turns `false` at the Escape; it used to stay `true`.

### Layout, lists and paths

- Changed: a `path` may keep what it read of a literal `commands` table with no signal or metatable in it while the node's declaration stays the same. Editing that table in place is no longer reliably drawn when one of the path's bound properties, such as `shift`, changes; bind `commands` to a signal and `:set` the edited table. A signal inside a literal `commands` still updates it, and declaring the node again with any value changed reads it again.
- Fixed: a `path` with a long literal `commands` list no longer reads the whole list again each time one of its bound properties, such as `shift`, changes. 100 paths of 250 points with `shift` bound to a signal written every 16 ms used all of one core and updated 12 times a second; they now update 62 times a second at 12% of one core.
- Changed: scrolling a narrow list of long wrapped text, such as notification bodies in a slim panel, uses less CPU: 2.4% instead of 3.9% on a 350 px wide list of 500 rows of 2,000 characters. Its peak memory is 3 to 4 MiB higher.
- Fixed: when a long scrolling `list` gets wider or narrower (taller or shorter, for a horizontal one) and its rows change length, its scroll range follows the new lengths: at once for a direct change, and after a `width` animation once it ends. When the rows got shorter it used to keep the old, longer range, so the wheel could scroll past the last row until the list next laid out. The offset does not move unless it is past the new end.
- Fixed: the text layout the shell keeps is capped at about 32 MiB. Scrolling a list of long text, such as long notification bodies, uses less CPU and memory: 2.2% instead of 3.5% and 125 MiB instead of 131 on a 500-row list of 2,000-character rows.
- Fixed: a gradient whose last stop sits below 1, such as `{ { 0, "#FF0000" }, { 0.5, "#0000FF" } }`, holds the last colour out to the end, as CSS does. Past that stop it painted nothing, so a background showed through, a border edge vanished and a mask hid the node.

### Effects

- Fixed: an `effect.shader`, or a `shader` node inside an `effect`, that reads its size (`u_size`) or outline (`mantle_sdf`) redraws after the output scale changes. Where the node and its contents kept their pixel size, such as a full-screen one when the scale goes from 1 to 1.5, it kept showing the picture drawn at the old scale.
- Fixed: nested `effect.shader` nodes with `opacity` below 1 fade their subtree by the product of their opacities when the GPU refuses their offscreen textures. The inner layer used to replace the outer fade, so two at 0.5 drew at 0.5 instead of 0.25.
- Fixed: a surface with `clip = "none"` holding a rotated, scaled or moving node under an `effect` such as `blur` no longer ends the shell on its first paint, and on every restart after it.

### Images and icons

- Changed: an animated GIF, WebP or APNG shown at its own size, or in a box larger than it, holds its frames in less memory while it plays, so a long clip keeps more of its frames within the memory budget. For example, a 100-frame 480x270 GIF where every pixel changes held 51 MB of frames and now holds 13 MB, and the shell drawing it uses 117 MB instead of 154. That clip takes about 20 ms longer to load, on the thread that draws the shell unless the `image` sets `async = true`, and 0.13% more of a CPU core while it plays; a longer clip, keeping more frames, can take longer still to load.
- Changed: an icon name is looked up in its theme's `icon-theme.cache` when the cache is at least as new as the theme directory, as GTK apps do. A name no theme has, such as an unknown notification `app_icon`, costs about 2 ms instead of 6 ms on a theme that inherits from three others, and an installed name about two thirds as long. A file dropped into an existing icon directory leaves the cache current, so it draws only after `gtk-update-icon-cache -f <theme dir>` and a shell restart. In such a theme an `.svgz`, `.ico` or `.bmp` icon is found only in a scalable directory.
- Changed: an animated GIF saved with every frame full size, as many tools write them, holds the part of each frame that changed while it plays, not a whole frame, even when a frame clears its area when it ends. A 50-frame 480x270 clip of a moving shape from ImageMagick held 26 MB and now holds 1.4 MB; a 100-frame 480x270 moving-square clip whose frames clear each time held 51 MB and now holds 0.45 MB. A frame that restores its area when it ends still makes the next frame hold all of that area.

### Capabilities

- Added: apps that hold sleep via `org.freedesktop.PowerManagement` (such as Chromium-based browsers) now keep the machine from suspending and show in `mantle.idle.sleep_inhibitors`.
- Added: `mantle.idle` exposes logind `sleep` block inhibitors as `sleep_inhibited` and `sleep_inhibitors` (excluding `delay` inhibitors). Idle thresholds still fire while one is held.
- Fixed: `balance` on `mantle.audio` sinks and sources reads as set, such as `0.1`, not as `0.10000000149011612`.
- Changed: `mantle.notifications.feed` holds the newest 200 notifications, up from 20, and the server keeps up to 1,000, up from 100, before dropping the oldest.
- Fixed: on Arch, two shells in one login, such as a test shell beside your own, no longer run `mantle.updates` checks at the same time. One could store the other's half-downloaded repo database, even after the shell that started the download exited. A check that starts while another shell's download runs fails with `check_error`; a scheduled one retries on the failed-check backoff, which starts at 5 minutes.
- Fixed: a tray app sending a huge icon in its item properties or menu, or a media player sending large binary data in its track metadata, no longer causes a memory spike in the shell.
- Fixed: a notification action whose key is longer than 256 bytes is left out of `actions`. A sender could pass megabyte keys, which the shell kept for every queued notification and which could stop `mantle.notifications.feed` from updating.
- Fixed: a media player reporting a nonsense playback position, or a PipeWire client sending a malformed audio parameter, no longer ends the shell, taking a locked session's lock screen with it.

### CLI and supervisor

- Fixed: a shell started with `mantle -d` from a terminal app, such as an editor's built-in terminal, keeps running when that app quits. Under a systemd user session it now runs in a scope of its own.
- Changed: an idle shell wakes 2 fewer times a second and runs 2 fewer threads.

## 0.14.0 - 2026-11-18

The "turns out there were a lot of bugs" release, also known as the "Mythos 5.2 happened" release: pointed at the codebase, it kept finding things. 109 fixes, 8 breaking changes, 3 changes, and one lonely new feature (locking before suspend). Read Breaking first; each entry names the edit. Cursed SVGs now fail to load instead of eating your RAM.

### Breaking

- Breaking: `mantle.storage:open`, `mantle.storage:set`, `palette.quantize`, `mantle.notifications:set_sound` and `mantle.android_connect:send_files` raise on a relative path. They used to do nothing, or for `palette.quantize` resolve against a working directory nothing sets. Give an absolute path, or one starting with `~/` (not for `send_files`); build a storage or `palette.quantize` path from `mantle.config_dir`. `set_sound` still plays only files under `/usr/share`, `/usr/local/share`, `/opt` or `$XDG_DATA_HOME`.
- Breaking: names passed to `hover`, `focused`, `focus_visible`, `pointer`, `scroll` and `geometry` may be freed once no node binds them and no Lua value holds them, so names built from changing ids no longer grow memory. A freed name starts fresh: a node removed rather than hidden, or one only an unplugged output showed, can lose its scroll offset and `hover_rect`. List a `scroll` in `reset_on_close` for a reset you can rely on.
- Breaking: a capability action argument, a `process.detach` option or a `mantle call` answer that `json.encode` refuses raises instead of being sent. That covers a table indexed from 1 that is more than half holes, such as `{ [12] = true, [97] = true }`, which was sent as an object keyed `"12"` and `"97"`; a `json.decode` array given a named key; and a NaN or infinity inside a table, which was sent as `null`. Key sparse tables by string (`{ ["12"] = true }`) or list the values (`{ 12, 97 }`).
- Breaking: `opacity` fades an `effect.shader`'s output, so a node at `opacity = 0` no longer leaves alpha its shader adds (an outline or a glow) on screen, and at 0.5 the whole effect is half strength. The program now reads the subtree before the node's `opacity`, so a branch on input alpha sees it unfaded, and overlapping children fade as one group. To keep a shader's output unfaded, move `opacity` to a child that holds the content.
- Breaking: an SVG draws only the filter effects Qt draws: `feGaussianBlur`, `feOffset`, `feFlood`, `feMerge`, `feMergeNode`, `feComposite`, `feColorMatrix` and `feBlend`. An SVG with any other `fe*` element fails to load; some, such as `feTurbulence`, could abort the Renderer. Extreme values in the accepted ones, and CSS `filter` blurs and drop shadows, still can. No installed icon uses another; re-export your own SVG without it.
- Breaking: an SVG shown by an `image`, `icon` or mask that would decode an embedded picture more than once, through `<use>`, a marker, mask, clip path, pattern or filter, fails to load. Re-export it so the picture is drawn once.
- Breaking: an SVG whose `<image>` links a picture by anything but a `data:` URL, such as an absolute path, draws without it, and the log names the SVG. Embed the picture as a `data:` URL.
- Breaking: `capture.live` takes at least 0.001 frames per second, and a smaller positive rate such as `1e-20` is refused at load like `0`. It used to pass the check, then abort the shell on its first capture. Set 0.001 or more.

### Text and fonts

- Fixed: text with characters the loaded fonts lack, such as emoji, symbols or a notification or window title in another script, no longer freezes the shell, about 1 s per 100 such characters. At startup the shell waits up to about 0.1 s for those fonts, so its first frame shows them. After that, such text appears at once with missing-glyph boxes, which fill in as the fonts covering them load, about 15 ms each, so 100 such characters can take 1.5 s.
- Fixed: text already shown switches to a font that loads later and suits it better, as for missing-glyph boxes: bold or italic text drawn by slanting or thickening the regular face takes the family's real bold or italic file once a node names that family, and a joined emoji or a thin space drawn from a face that lacks part of it, such as the joiner, takes a face that has all of it. It used to keep the first face until the text changed.
- Fixed: once a font loads, a long scrolling `list` re-estimates the items after the ones it builds, so its scroll range and `reveal` follow the new font from the list's next layout. The offset does not move. When a font joins a family already loaded, such as the family's real bold file where bold was drawn by thickening the regular face, it re-estimates every such item from the sizes of the items it built; it used to keep their old sizes until each item was shown. When a font for missing-glyph boxes loads, it re-estimates them instead of keeping the box widths they showed until each was shown; the items before the ones it builds do not move either, and built items that showed boxes take their new size.
- Fixed: a `text` with `wrap = "word"`, and a `multiline` `textfield`, break a word wider than the box inside the word, as documented. It used to stay on one line, cut off at the box edge; with `max_lines` and `elide` it showed no ellipsis and `elided` stayed `false`.
- Fixed: a `text` with `wrap = "word"` and left or right `padding` is as tall as the lines it draws, and a content-sized one stays on the line it was measured at. Its last lines used to draw over whatever sat below. A multiline `textfield` with padding grows the same way.
- Fixed: a `text` without `wrap = "word"` ignores `max_lines`, as documented. Its box used to stop at `max_lines` lines while every line still drew, over whatever sat below.
- Fixed: a content-sized `text` with `elide` and left or right `padding` shows its whole content, and `elide = "start"` or `"middle"` no longer drops a character when layout rounds the box a hair narrower. About one width in twenty used to lose its last character to an ellipsis.
- Fixed: a content-sized `text` with `wrap = "word"` and `max_lines` is as wide as the lines it shows, plus the ellipsis an `elide` adds. It used to be as wide as its widest line, dropped ones included.
- Fixed: a `text` whose content holds `\n\r` draws the empty line between them, as its box already counted.

### Text fields and keys

- Fixed: a field whose `on_cancel` turns its panel's `keyboard_interactivity` to `"none"` on Escape no longer has the panel's `autofocus` field re-armed before the compositor takes the keyboard away, which called that field's `on_change` a second time with its initial text.
- Fixed: a multiline `textfield` whose `font_size` or other font property changed resizes when the next edit changes its row count. It could keep its old height until a later edit.
- Fixed: Ctrl+A, Ctrl+Z, Ctrl+Y, Ctrl+X, Ctrl+C and Ctrl+V in a `textfield` follow the letter the layout types. Under Dvorak or Bépo, Ctrl+X, Ctrl+C and Ctrl+V used to act on the QWERTY positions, and a key typing punctuation, a digit or an accented letter could paste or undo. Layouts without Latin letters, such as Russian, still use the QWERTY keys.
- Fixed: a paste into a `textfield` lands unless that field was edited, its caret or selection moved, its `masked` changed, or it lost focus while the clipboard was read. Scrolling a `multiline` field, an input method switching, or an edit in another field used to drop it.
- Fixed: a focused `textfield` calls the `on_change`, `on_submit` and `on_cancel` its node declares now, and follows its current `escape`. After a rebuild or reload replaced them, it used to call the ones it had when focused. Removing a handler stops its calls, and a signal giving a focused plain field a `secure_submit` target stops keys reaching its old handlers.
- Fixed: a key held while the surface with the keyboard is hidden, such as one whose `on_key` hides its own popup, stops repeating. It used to repeat into the next focused field, and its release could reach an `on_key_release` it was never pressed in.
- Fixed: a multiline `textfield` you scrolled keeps the same text at its top when a font for missing-glyph boxes loads, or its width, `font_size` or `line_height` changes. It used to keep its pixel offset, so another row showed at the top.

### Surfaces, popups and focus

- Fixed: a reload that changes several surfaces sends them to the compositor together, with any surface it removes, so they change on the same frame. A surface still waiting for the compositor's frame callback shows its change a frame later. Its surfaces used to reach the screen one or two frames apart, and a removed one vanished up to four frames before the rest changed.
- Fixed: a panel whose `keyboard_interactivity` is bound and turns on from `"none"` focuses its shown `autofocus` field, so `mantle input <panel> type` works before the compositor hands it the keyboard. Its `focused(name)` then stays `true` while the panel waits for the keyboard, unless another shell surface holds it or `keyboard_interactivity` returns to `"none"`. It used to stay unfocused until the panel got the keyboard, usually from a click. A field typing in another shell surface keeps the keys until the panel gets the keyboard, then keeps its draft.
- Fixed: a shown panel whose `keyboard_interactivity` turns from `"none"` to `"on_demand"` is remapped, so a compositor that focuses such a panel only when it appears (Hyprland, niri, sway, river) can hand it the keyboard, and typed keys reach its `autofocus` field instead of the focused app. sway does so only for `"top"` and `"overlay"` panels, Hyprland not under a pointer constraint. An `output = "active"` panel may move to the output the compositor picks. With the pointer on an app window, every copy of an `output = "all"` panel is remapped, and the compositor picks which one gets the keyboard. A panel that reserves an `exclusive_zone` or has a popup open or opening is not remapped, nor one under the pointer: a flip made while the pointer rests on the panel, including a click inside it, gets the keyboard on the next click. Use `"exclusive"` to take it at once.
- Fixed: a `grab = false` popup shown together with its parent panel, or on a panel just remapped because its `keyboard_interactivity` turned on, opens once the compositor has configured the panel. It used to open on a panel with no size yet, so the compositor could misplace or refuse it. A `grab = true` popup still opens at once, since its click only counts that turn.
- Fixed: a popup with no `width` or `height` that is `visible` when the shell starts opens once its parent panel is configured. It used to stay closed, logging "sized (0.0, 0.0), so it is not opened yet". A popup declared before its parent panel no longer warns at startup that its `parent` names no surface that is shown.
- Fixed: a popup opened from a panel on one output stays open when that panel hides on another output.

### Layout, lists, signals and animation

- Fixed: `hover(name)` turns false when its node is removed or loses its `hover` property, keeping its last `hover_rect`, and `mantle input` moving to another surface clears the previous one's hover.
- Fixed: a `geometry()` signal, and signals derived from it, keep their previous rect when a layout pass fails or a reload is rejected. They used to take the rejected pass's rect.
- Fixed: a `geometry()` reader hears a rect that settled while an endless `opacity` or other paint-only loop on the same node still runs.
- Fixed: a non-boolean `hittable`, such as `"yes"`, is a config error naming the property. It used to crash the shell, and `mantle check` passed it.
- Fixed: a `row` or `column` with a set `width` or `height` and a `homogeneous` signal flipped to `true` gives its children equal shares.
- Fixed: the items a `list` keeps follow a `direction` signal that flips. A `"fill"` item used to keep the old axis.
- Fixed: a `list` with `scroll` whose `height` a tween grows past its built rows builds the missing rows on the next pass. They used to show blank until another pass.
- Fixed: a `width` or `height` signal that resolves to nothing on a reused `list` item follows the content again once its tween settles.
- Fixed: `animate` on `spacing` and `line_spacing` eases between negative values. It used to clamp them to 0.
- Fixed: a `font_size`, `stroke_width` or other number in an `animate.exit` that the node never set starts from the property's default, not from 0.
- Fixed: `delay` and `pulse` over a signal that builds a new table on every read settle. A table counts as unchanged when its entries are equal plain values or the same function or userdata; one they cannot compare, such as a subtable of the last one or over 256 entries, is taken when its hold or window ends. The `delay` used to wake the shell once per hold forever, and the `pulse` to read true forever.

### Effects and blur

- Fixed: on Hyprland, a popup with `compositor_blur` no longer shows a hard-edged blurred rectangle over the whole popup while its glass is hidden: faded below half opacity, switched off, or still fading in from 0. This covers popups of panels under a `blur_popups` layer rule and of windows under `decoration:blur:popups`. One blurred logical pixel remains at the popup's top-left corner meanwhile; an `ignore_alpha` layer rule should hide it (untested).
- Fixed: a panel with `compositor_blur` whose glass starts hidden, such as a card fading in from 0, is no longer blurred whole by a blanket compositor blur rule (Hyprland's `layerrule blur`) until the glass shows. Such a panel now opts out of the blanket rule from its first frame, as it already did once its glass had shown.
- Fixed: a `compositor_blur` box whose `opacity` fade-in interrupts an unfinished fade-out with a different `animate` entry (duration, easing or a spring), or that leaves through `animate.exit` early in its fade-in, switches its blur at half the fade's peak. It used to switch it on at once, at an opacity as low as 0.03, or as the exit began.
- Fixed: a shader with `input = "desktop"` reads under opaque paint (text, a border, a card) as the nearest desktop pixel above, below or beside it, instead of repeating each row's edge pixel across the block in horizontal streaks. A row fully covered by paint now shows the desktop from nearby rows instead of nothing.
- Fixed: a `compositor_blur = true` box whose `opacity` tweens in from 0 or out to 0, keyframes included, gets the compositor blur once its opacity passes half the highest value the tween reaches, and loses it there on the way out. It used to blur at full strength from the first frame above 0. A box at rest, or fading between two values above 0, blurs as before; use `effect.backdrop` for blur that fades.
- Fixed: a node with `effect`, `clip = "rounded"` or `mask` larger than the GPU's largest texture paints inside its parent's clip without that effect, clip or mask. It used to vanish or paint unclipped. A node whose `mask` is another node draws nothing at that size.
- Fixed: an `effect` whose `shader` table a getter rebuilds each pass no longer restarts its running tween.
- Fixed: a node with an `effect` layer, such as `blur`, and a backdrop `shader` with `padding` draws the shader's reach when the box itself is clipped out.
- Fixed: tearing down a `lock` surface with `compositor_blur = true` before its first configure, such as when the compositor refuses a lock, no longer disconnects the shell.

### Images, SVG and capture

- Changed: an `image` showing an SVG or SVGZ file decodes on a worker whatever `async` says, so it appears a frame or more after the first instead of freezing the shell while it draws. `icon` is unchanged.
- Fixed: an `image` that decodes on a worker (`async = true`) into a box of another shape than its picture, such as a 16:9 photo with `fit = "cover"` in a square, draws equally sharp on every open. Later opens used to draw a smaller cached thumbnail, blurrier and cropped wider.
- Fixed: an `image` with `source_blur` that decodes on a worker keeps drawing its previous size, scaled, while a resize decodes. It used to vanish for the length of a size animation.
- Fixed: an `image` with `async = true`, or `palette.quantize`, rereads a file replaced within the same second as its thumbnail when its size changed. Thumbnails written before this version, or by programs without `Thumb::Size`, are still trusted on their timestamp alone.
- Fixed: an `icon` or SVG `image` drawn larger than 8192 px a side, such as `icon { size = 30000 }`, renders at 8192 px and scales up, as a raster image already did. It used to rasterize at full size, 3.6 GB for that icon, and could crash the shell.
- Fixed: an SVG shown by an `image`, `icon` or mask fails to load instead of exhausting memory or overflowing the stack. The limits: 8 MiB compressed, inflated or entity-expanded, gzipped once, 256 levels of elements or `<use>` hops, no `<use>` cycle, 256 clip paths, masks and markers, 16 patterns. Embedded `data:` pictures draw blank past 8192 px a side or 67 megapixels in total, as does an SVG nested more than one level or past the shared 8 MiB budget.
- Fixed: an icon theme's `index.theme` or GTK's `settings.ini` that is a FIFO or over 1 MiB reads as absent. A FIFO there used to freeze the shell.
- Fixed: a `capture` of a rotated or flipped output draws upright through `ext-image-copy-capture-v1` when the compositor reports the frame's transform, and through `wlr-screencopy` when the output is turned 90 or 270 degrees (flipped or not), as on niri and Pinnacle. It used to draw sideways or mirrored, and an ext `region` on it showed the whole output with a warning. A wlr capture of an output turned 180 degrees or only flipped still draws as the compositor sends it.
- Fixed: a `capture` node whose GPU buffer the compositor refuses switches to the slower CPU copy and logs a warning. It used to disconnect the shell, which restarted and hit the same refusal on every start.
- Fixed: a compositor reporting a capture size or damage rectangle too large for a buffer no longer aborts the Renderer; that capture is refused.

### Capabilities

- Fixed: a media player or an app holding the screen awake can no longer restart the shell in a loop with a huge title, art URL or reason. `mantle.mpris` lists at most 8 players, picking up a left-out one when another leaves. Track title, artist, album, album artist and genre stop at 1024 bytes, other text at 256; track and playlist entries with longer ids are left out; an `art_url` or `url` over 4096 bytes is ignored. `mantle.idle.inhibitors` text stops at 256 bytes and lists at most 64 logind holders, and a `ScreenSaver` client past 16 holds, or 64 in all, gets an error. A state still too large to send is skipped until it fits.
- Fixed: a media player that stops answering no longer keeps other players out of `mantle.mpris.players` for up to about 100 seconds.
- Fixed: `mantle.mpris` actions sent to one player run in order, so `seek` then `control("next")` no longer lands on the next track. A player that stops answering holds up only its own actions; past 32 waiting, new ones are dropped with a warning.
- Fixed: `mantle.mpris` reports `length = nil` for a live stream in Firefox or Zen, as for any player without a length. It used to report Firefox's "infinite" marker, which drew as about 2.5 billion hours.
- Fixed: `mantle.mpris` reads a track `length` sent as an unsigned integer. Such tracks used to have no `length`, and a seek past their end was not clamped.
- Fixed: `mantle.mpris:seek` on a player without `mpris:trackid` does nothing when the player cannot report its position. It used to seek from a stale position, seconds off.
- Fixed: when another tray host such as waybar exits and Mantle takes over, running tray apps register with Mantle and show in `mantle.tray.items`. They used to stay hidden until restarted.
- Fixed: a tray item that changes its icon, title, tooltip, status or menu while the shell first reads it shows the change.
- Fixed: a tray item from a Qt app that sets its menu after showing its icon gets that menu, and `menu` turns `nil` when the app takes it away.
- Fixed: `mantle.tray` caps the tray at 32 items, 512-byte object paths and 4096 menu nodes across all items, so a flooded session bus cannot push it past the frame limit. An item past 32 waits and enters once another leaves; up to 64 wait, and later ones are dropped. Each app's first refused item logs a warning.
- Fixed: `mantle.network` joins and forgets a Wi-Fi network whose name is not UTF-8, listed with `�` in `ssid`, and no longer mixes up networks whose names differ only in those bytes. Joining used to save an unusable profile, re-ask a saved password or join the other network. When two networks in range share a name, `connect` fails with "several networks share this name" and `forget` deletes nothing.
- Fixed: `mantle.network:connect` and `connect_vpn` wait 90 seconds, up from 45, before failing with `connection timed out`, and a timed-out Wi-Fi join is stopped. It used to keep connecting after showing the error, leaving a retyped key unsaved.
- Fixed: `mantle.network.vpn_secret` clears when NetworkManager restarts. It used to stay up for 2 minutes and block the restarted NetworkManager's own secret requests.
- Fixed: `mantle.bluetooth:pair(mac)` no longer fails after 25 seconds while a device waits for you to confirm a code, type a PIN or press a button. A pairing unfinished after 90 seconds is cancelled.
- Fixed: `mantle.bluetooth:forget` removes a device under a second Bluetooth adapter. A device paired to both adapters still lists twice.
- Fixed: virtual devices from `set_virtual_devices`, except null sinks, appear when PipeWire starts after `mantle`, as at a login where PipeWire is late. They used to stay missing until PipeWire restarted.
- Fixed: `mantle.audio` falls back to the lowest-id sink and source when PipeWire's default-device metadata is cleared, such as with `pw-metadata -d`.
- Fixed: on Hyprland, `mantle.workspaces` and `mantle.windows` reconnect after the event socket drops or is not up at start. They used to freeze until a restart; while disconnected they are empty.
- Fixed: on Hyprland, `mantle.workspaces:focus` and `mantle.windows:move` accept a workspace number with a leading `+`, such as `"+3"`.
- Fixed: on sway and Hyprland, a window title that is not UTF-8 no longer empties or freezes `mantle.workspaces` and `mantle.windows`; the bad bytes show as `�`.
- Fixed: a notification body image given as a `file://` URI under a trusted icon directory shows, as a plain path does.
- Fixed: a notification picture sent as raw pixels with padded rows, as GTK apps send an RGB image whose width is not a multiple of 4, shows in `image_path`.
- Fixed: `mantle.applications` starts a program in the directory its `.desktop` file names in `Path=`, as Wine and Steam launchers expect.
- Fixed: `mantle.applications` reads the `\s`, `\n`, `\t`, `\r` and `\\` escapes in `.desktop` values, so a Wine launcher's Windows path keeps one backslash per `\\`.
- Fixed: `mantle.applications` skips a FIFO or device named `*.desktop`. Scanning one used to block forever.
- Fixed: an update started with `mantle.updates:install()` keeps running if the shell restarts or crashes, and survives output that is not UTF-8. Its full output goes to `$XDG_RUNTIME_DIR/mantle/install.log`; `install_log` shows the last 200 lines, each cut to 4 KiB, bad bytes as `�`. After a restart the shell does not show that update, and `install()` fails until it and any process it left running exit.
- Fixed: `mantle.updates:install()` is no longer refused after an install that left a process running, such as a build daemon an AUR helper started. It used to be refused until that process exited.
- Changed: a failing scheduled `mantle.updates` check retries after 5 minutes, then 10, 20 and so on up to the configured `interval`, instead of every 5 minutes, so an offline machine stops running `curl` 12 times an hour. A machine back online can wait up to one `interval` of awake time for the next scheduled retry; `check()` still runs at once. A successful check returns to the usual schedule.
- Fixed: `mantle.updates:configure({ interval = ... })` counts time asleep, so a daily check on a laptop that sleeps overnight runs daily.
- Fixed: on Arch, a `mantle.updates` check slower than 10 minutes no longer leaves a second check running beside it, which could store a half-downloaded repo database and fail later checks. `checking` stays `true` until it ends; each repo database download gives up after 10 minutes instead.
- Fixed: with `aur = true`, `mantle.updates.packages` leaves out AUR packages that `IgnorePkg` names, as it did for repo packages.
- Fixed: a video holding the screen awake through `org.freedesktop.ScreenSaver` keeps its hold when another app releases a hold logind refused, so the screen no longer idles mid-video.
- Fixed: a `mantle.processes` program paused with `SIGSTOP` is continued when stopped, so it can handle its stop signal, such as a recorder finishing its file. At shutdown the programs stop together.
- Fixed: `mantle.sysinfo.gpu` samples `nvidia-smi` before `nvtop`, and rounds fractional `nvidia-smi` temperatures instead of reporting `temp` as `nil`.
- Fixed: `mantle.sysinfo` `cpu_percent` no longer counts guest time twice, which read low while virtual machines ran.
- Fixed: `mantle.sysinfo.disks` keeps its last list when `lsblk` prints something unreadable.
- Fixed: without the `input` group, `mantle.keyboard`'s layout or backlight no longer reverts to an older value when a `caps_lock`, `num_lock` or `scroll_lock` poll lands at the same moment.
- Fixed: the first `persistent_table` for a file reads it in the background, so a slow or network home directory no longer stalls every other `mantle.*` capability while it reads. The store reads its defaults until the file lands; `set` calls made meanwhile are kept and win over the file.
- Fixed: a `persistent_table` whose `defaults` change reads the new defaults after a reload for keys the file lacks. A key already read kept the old default until a restart.
- Fixed: an in-place reload stops `mantle.folders:watch` watches that `shell.lua` no longer declares and drops them from `mantle.folders.watched`. They used to keep pushing changes until a restart. Kept watches keep their listings instead of resetting `ready`.

### Lock, security and privacy

- Added: a config with a `lock` locks before the machine suspends, from the lid, `systemctl suspend` or anything else. The suspend waits up to 3 s for the lock screen to show, then goes ahead. A suspend while the shell restarts after a crash waits the same way. It used to suspend unlocked, so the desktop showed on resume.
- Fixed: a second shell in the same login, such as one in a nested compositor, no longer changes whether the first shell relocks after a restart. A shell restarted while locked across this upgrade may not relock that once.
- Fixed: a PAM module slower than 30 seconds, such as a slow second factor, sets `mantle.lock.error` to `authentication error: the module did not answer in time; try again`. It used to say authentication is unavailable.
- Fixed: logs and errors no longer quote a value that could be a password or a Bluetooth PIN. A message between `mantle` and its shell process that fails to decode is logged by its position only. A capability action's argument error names the argument's type, not its value: `bad argument #2: expected a number, got string`. The `process` log lines no longer print a command's arguments or a message's contents.
- Fixed: `mantle` no longer risks killing an unrelated process that reused a hung shell process's pid, 5 s after the hang.
- Fixed: a table holding one subtable many times over, such as 40 levels of `{ t, t }`, raises "more than 1048576 values" as a capability action or `process.detach` argument, fails a `mantle call` answer, and lists by name alone in a bare `mantle set`. It used to exhaust memory and abort the shell.

### CLI, check and supervisor

- Fixed: `mantle check` refuses a property of a panel, window, lock or shown popup that is bound to a signal and resolves invalid in any check pass, such as `exclusive_zone = state("zone", 0)`, naming the line. It used to pass, and the shell logged a warning at start and kept the property's default. Hidden popups are not checked this way, since their `anchor_rect` may be set only when they open. The `exclusive_zone` error now says `0` is `false` and `-1` is `"ignore"`.
- Fixed: after an upgrade that changes how `mantle` and its shell process talk, a running `mantle` logs both protocol versions, stops and starts the installed `mantle` in its place with the same arguments, instead of restarting the new shell process in a loop. A locked session stays locked, and the lock screen comes back. If the installed `mantle` cannot start or still disagrees with its shell process, it exits with status 76; start `mantle` again once the upgrade finishes. Upgrades that keep the protocol respawn as before, and `mantle set` and other CLI commands keep connecting across versions. Applies to upgrades from this version on.
- Fixed: a message from `mantle` that its shell process cannot read under the same protocol version is skipped, with one warning per kind of message, when losing it is safe. It used to restart the shell process in a loop. A lock request it cannot read locks the screen, where it used to leave the session open while the shell restarted. One that arrives after a lock was asked for still restarts it, and the lock screen comes back with a fresh password prompt. An idle event or a kind of message the shell process does not know still restarts it.
- Fixed: on a compositor without `wlr-layer-shell-v1`, `wl_compositor` or `wl_shm`, `mantle` logs the missing protocol and stops. It used to respawn the shell in a loop for the whole session.
- Fixed: a restarted Renderer connects even while idle `mantle` commands hold all 64 control connections. It used to be turned away.
- Fixed: `mantle check` warns about a cut shadow inside a hidden panel, popup or window, laid out as if shown. It used to skip hidden surfaces. One that is hidden in every check pass and whose content fails to lay out shown gets a `hidden <role> "<id>" not checked` warning with the error, such as `hidden popup "menu" not checked`, and does not fail the check.
- Fixed: a failing `mantle check` prints only its diagnostic. An action an `on_change` handler ran during the check used to log an error line first, once per sample pass.
- Fixed: `mantle input <surface> type` on a surface whose shown textfields have neither `on_change` nor `on_submit` says so. It used to answer "no textfield is focused ... press one first", though such a field never takes focus.
- Fixed: `mantle log` keeps recording after the terminal the shell started from closes, and the terminal keeps its copy if the log cannot be written.
- Fixed: `mantle call` fails with "over the frame cap" when the answer is too large to send. It used to wait forever.
- Fixed: live reload resumes after the config directory is renamed away and recreated, or deleted while it held a symlinked subdirectory. Edits used to stop reloading until a restart.
- Fixed: `mantle init` writes a valid `.luarc.json` when the stub directory's path holds a quote or backslash.
- Fixed: `mantle` given an argument that is not valid UTF-8 prints a usage error and exits with status 2. It used to panic.
- Fixed: the type stubs accept a popup `anchor_rect` without `x` or `y`, as the engine does.
- Changed: building from source requires Rust 1.100 or later.

## 0.13.3 - 2026-11-10

- Fixed: `mantle.lock` and `mantle.polkit` publish their idle state at startup, so `computed` and `:map` over them run without waiting for a lock or authentication request. After a restart while locked, `mantle.lock` stays `nil` until the lock is taken again.

## 0.13.2 - 2026-11-10

- Fixed: `icon` nodes use the icon theme set with `gsettings set org.gnome.desktop.interface icon-theme`, read through the desktop portal, and redraw when it changes. They used to fall back to `hicolor` without a GTK `settings.ini`, and a theme change needed a restart.
- Fixed: `mantle.updates` reports the current package and install step counts when pacman runs without a terminal.
- Fixed: `mantle.audio:set_default_sink` and `set_default_source` choices stick. A volume change no longer moves the default back to the highest-priority device.

## 0.13.1 - 2026-11-09

- Fixed: `process.run`'s `on_exit` and `capture`'s `on_done` fire as soon as the command exits. A command that closed its output and kept running used to report its exit up to 100 ms late.
- Added: `image` and `icon` nodes load `.ico` and `.bmp` files, so an app whose only icon is a `.ico` (`/usr/share/pixmaps/<name>.ico`) shows it.
- Fixed: an `image` node's SVG draws its embedded `<image>` PNG, JPEG, GIF and WebP pictures. They used to draw blank.
- Changed: `mantle.keyboard`'s `caps_lock`, `num_lock` and `scroll_lock` stay live without the `input` group, up to 250 ms late. They used to freeze at their startup values.

## 0.13.0 - 2026-11-06

- Added: `mantle.audio.cards` lists each ALSA and Bluetooth sound card with every profile it offers (`index`, `name`, `description`, `available`) and the `active` one, so a config can switch one card between analog and HDMI. Unplugged profiles stay listed with `available = false`.
- Breaking: `mantle.audio:set_bluetooth_profile(device, index)` is now `mantle.audio:set_card_profile(device, index)`, and takes any `cards[].device`. Rename the call.
- Breaking: `mantle.audio.bluetooth` is gone; Bluetooth cards are in `mantle.audio.cards`, with a `mac` to join `mantle.bluetooth`. Each profile carries the `codec` it names, if any, and unavailable ones stay listed: a codec picker reads `profiles` where `codec and available`, instead of `codecs`.
- Added: Each `mantle.audio` sink and source carries its own `volume`, `muted` and `balance`, the `card` (a `cards[].device`; `nil` for a virtual device) it comes from, and its reboot-stable `node_name`, so a mixer can show and set every output, not only the default, and group outputs by card.
- Breaking: `mantle.audio`'s `volume`, `muted`, `balance`, `source_volume` and `source_muted` are gone: read the `active` entry of `sinks` or `sources`.
- Breaking: `mantle.audio:set_volume`, `set_muted`, `toggle_mute` and `set_balance` take a `sinks[].id` or `sources[].id` first: `set_volume(sink.id, 50)`. `set_source_volume`, `set_source_muted` and `toggle_source_mute` are gone; pass a source's id to the same actions. `set_sink_channel_volume` and `set_source_channel_volume` are now one `set_channel_volume(id, index, volume)`.
- Added: `mantle.audio.cards[].ports` lists each card's ports (`index`, `name`, `description`, `type`, `direction`, `available`, `profiles`), and `mantle.audio:set_port(card, index)` switches one, such as speakers to headphones. Unplugged ports stay listed with `available = false`.
- Added: `mantle.audio.apps[].target` is the sink an app plays into, or the source it records from, and `mantle.audio:set_app_target(id, device)` moves it; `nil` returns it to the default.
- Added: `mantle.audio:set_virtual_devices(devices)` declares null sinks, combined sinks, loopbacks, echo-cancelled microphones and filter chains such as an equalizer. Each appears in `sinks` or `sources`, PipeWire's module arguments pass through `args`, and a reload keeps them until the next call.
- Added: `mantle.audio.cards[].ports[].active` marks the port a card routes through now, such as headphones rather than speakers.
- Added: `mantle.audio.apps[].pinned_to` is the device an app is pinned to with `set_app_target`, or by another mixer; `nil` when it follows the default or the device it names is gone. `target` stays the device it plays through.
- Added: Each `mantle.audio.cards[].profiles[]` entry carries `outputs` and `inputs`, how many sinks and sources it makes, so a picker can list output or input profiles without reading their names.
- Added: `mantle.audio:set_level_meters(ids)` meters those sinks and sources, and `mantle.audio_levels` carries their peaks (`levels`, each `{ id, peak }` in percent) up to 30 times a second, for VU meters. No call, no meter; an empty list stops them.
- Changed: `mantle check` fails when a config reads a capability field that does not exist, such as a field a release removed, and names the nearest one; a running shell still reads `nil`. It covers reads made while it evaluates and lays out the config; `on_click`, `action` and `timer` handlers do not run.
- Changed: `mantle check` fails when a capability `on_change` handler raises on sample data; before, it only logged a warning.
- Fixed: A content-sized node with `animate.height` or `animate.width` grows with a child's running animation. A pass between two frames, such as a disclosure's first open, used to freeze it until the child settled, so it stuttered.

## 0.12.1 - 2026-11-05

- Added: Packages point to what fingerprint unlock needs: `mantle-bin` lists `fprintd` as optional, the `.deb` suggests `fprintd` and `libpam-fprintd`, and the `.rpm` suggests `fprintd` and `fprintd-pam`.

## 0.12.0 - 2026-11-05

- Added: The lock screen unlocks with a fingerprint when fprintd has a finger enrolled. Packages install the `mantle-fingerprint` PAM stack. `mantle.lock.fingerprint` is `nil` while fingerprint is off, else `{ messages }` with pam_fprintd's lines. A missed scan never counts as an attempt.
- Added: `mantle.polkit.identities` lists the accounts a polkit request accepts, `identity` is the one it authenticates as (your own when offered), and `mantle.polkit:select_identity(uid)` switches to another.
- Added: `mantle.lock` and `mantle.polkit` gain `prompt` (`{ id, text, echo }`, PAM's own question, `nil` while PAM owes nothing) and `messages` (PAM's info and error lines). Two-factor codes, a re-asked password and fingerprint hints now reach the lock screen. Bind the secure field's `masked` to `not prompt.echo` to show a visible answer.
- Changed: The lock screen starts PAM when the session locks, so `prompt` is ready before you type. A password typed before PAM asks is held for its first masked prompt, and `authenticating` now means an answer is with PAM.
- Changed: A polkit prompt starts PAM on the first submit, so its `prompt` is `nil` until then.
- Changed: The release tarball no longer writes to `/etc`, so an upgrade keeps your edits. It puts the PAM stacks, with `-debian` variants for Debian and Ubuntu, and the polkit rule in `/usr/local/share/mantle/`; copy them to `/etc` once.
- Fixed: After a faillock lockout runs out, the first correct password on the lock screen unlocks. It used to fail once, because the lock kept the PAM attempt that had shown the lockout.
- Fixed: A lock screen no longer refuses a correct password once the account's password has expired. The session is already logged in, as GDM decides.
- Fixed: Polkit prompts in other languages show their real text instead of escape codes, and a visible polkit prompt is no longer answered with an empty line.
- Added: `masked = false` on a `secure_submit` textfield draws what is typed instead of the mask. Turning it off wipes what was typed under the mask.

## 0.11.2 - 2026-10-29

- Added: Animated WebP and APNG images (`.apng` files too) now play and loop in `image` nodes, like GIFs, and `playing` pauses them. Masks and a shader's `images` still draw the first frame. `source_blur` is ignored on them, as on GIFs. Still WebP and PNG files draw as before.
- Changed: A long GIF on a large canvas may now loop over fewer frames, and a GIF whose frames never change draws as a still.
- Fixed: On Hyprland 0.57, `mantle.workspaces`, `mantle.windows` and the special workspace list stayed empty whenever a special workspace existed. Hyprland 0.57 sends no `id` for specials.

## 0.11.1 - 2026-10-27

- Fixed: Images in a fast-scrolled list decode the ones now on screen first, and drop decodes for images no longer shown.
- Fixed: The Renderer settles about 3 MB lower after image-heavy use.
- Fixed: A missing `lsblk` now logs a warning instead of leaving `mantle.sysinfo.disks` silently empty.
- Fixed: Unreadable `/dev/input` devices log a warning naming the `input` group, instead of `caps_lock` and `num_lock` quietly stopping updates.
- Fixed: When screen capture can't use dma-buf, the warning names the cause, such as a render node the user cannot open.

## 0.11.0 - 2026-10-23

- Breaking: `mantle.network` drops its flat `scanning`, `strength`, `wifi_ip` and `available_networks`, which repeated the primary Wi-Fi interface. Read them from `wifi_devices[1]` (`nil` without Wi-Fi hardware).
- Added: `mantle.android_connect` lists your phone and other KDE Connect devices with battery, signal and pairing state, and can ring, ping, pair, send files and clipboard, switch plugins and clipboard sync per device, offer commands your phone can run on the PC, and show transfer progress and why browsing failed. It needs `kdeconnect-service` running.

## 0.10.0 - 2026-10-22

- Breaking: `file.write(path, text, on_done?)` is now `file.write(path, text, opts?, on_done?)`. Add `nil,` before an existing callback; a function in the `opts` slot raises.
- Added: `file.write(..., { in_place = true })` rewrites the file in place, so a program watching that one path keeps its watch.
- Added: `process.detach(cmd, args, { env = { NAME = "value", OTHER = false } })` and `mantle.applications:launch(id, { env = ... })` set or unset environment variables for the program they start; a string sets, `false` unsets.
- Added: `:map` and `computed` signals, and so `persistent_table` keys, have `on_change(fn(current, previous))`, run like a state's when a source's write changes the value. `delay` and `pulse` still have none.
- Changed: `file.read` no longer logs its errors; handle `err` in `on_done`.

## 0.9.1 - 2026-10-21

- Fixed: a `mantle.mpris` Firefox or zen player's `position` could fall up to a second behind after a play, pause or seek, and step back mid-track. Those browsers report `position` in whole seconds; Mantle now keeps the precise offset they send with each seek.
- Fixed: a `computed` reading another `computed` that had just changed ran its function a second time on the next unrelated layout pass.

## 0.9.0 - 2026-10-20

- Added: `mantle.mpris` players carry `pid`, the process that owns the player, so a config can match a player to its `mantle.audio.apps[]` stream by `pid` instead of by name. It is `nil` when the bus does not report one.
- Added: `mantle.audio.apps[].media_name`, PipeWire's `media.name` for the stream, such as a browser tab's `"YouTube Music"`, so a config can tell one app's streams apart. It updates as the tab navigates.
- Breaking: `state(name, initial)` raises when one evaluation seeds a name with a table and a scalar, such as `{}` then `-1`; rename one. Both calls used to return one signal, so the table's reader failed only once its node was built, often in a closed panel, and `mantle check` passed.

## 0.8.1 - 2026-10-19

- Changed: the LuaLS stubs type `mantle.tray` `menu_type` and `toggle_type`, `mantle.network` `vpns[].kind` and `mantle.bluetooth` device `category` as their literal values, so the editor flags a misspelled comparison. A tray menu entry with an unknown `menu_type` now reads as `"standard"`, and one with an unknown `toggle_type` has `nil` for both `toggle_type` and `toggle_state` (the state was `-1`).
- Added: `on_click`, `on_double_click` and `on_press` report a mouse's back and forward thumb buttons as `"back"` and `"forward"`. They used to be ignored. A handler that treats every button but `"left"` alike now also runs for them.

## 0.8.0 - 2026-10-17

- Breaking: `effect.shader`'s `u_input` and `u_input_blurred` may be larger than their content, so `texture()` on them reads past its edge. Read them with `mantle_input` and `mantle_input_blurred`.
- Changed: a `list` with both `key` and `scroll` builds only the rows near its viewport, so a 1000-row list costs about as much as 50. A row scrolled more than a viewport away plays no exit and loses its tweens, keyboard focus and text draft. Keep row state that must survive in a named `state`.
- Changed: the `--profile` idle report's `ms` columns start with `handlers=`: due timers, signal wakes, off-thread results and scroll steps. They used to count toward `resolve=`, which could show 130 ms with no resolve pass.
- Changed: `ToplevelHandle:resize` types its edge as a union of the eight edge names, so LuaLS flags a misspelled edge.
- Fixed: a `shape` with `corner` commands could cost about 1,000 times a rounded box to draw on every repaint. Mantle skips zero-length curves.
- Fixed: an idle shell spent about 1 ms per clock tick in the Lua garbage collector, run after every getter that allocates.
- Fixed: an idle shell showing an image from your home directory (a `~/Pictures` wallpaper) redrew the whole surface twice a second. Mantle watches image files with inotify, so an edited, replaced or deleted file repaints at once, shader `images` included. A symlink is still checked twice a second.
- Fixed: a `"fill"` scroll container under a `window`, `lock` or spanning `panel` with no size of its own grew to its content instead of the surface, so it never scrolled (since 0.4.0).
- Fixed: the .deb's lock screen and polkit agent refused every password. Its PAM stack named `system-auth`, which Debian and Ubuntu lack. It includes `common-auth` and `common-account` instead.

## 0.7.5 - 2026-10-16

- Changed: a getter, `on_change` handler, action or timer no longer fails at 2.5 ms of CPU, which broke configs on slower machines. It fails at 50 ms, as a runaway: `exceeded the 50ms CPU limit for one evaluation`. Past 2.5 ms the log warns once per signal and names the slowest one.
- Added: [`mantle-bin`](https://aur.archlinux.org/packages/mantle-bin) on the AUR, published from each release's binaries.
- Fixed: on NVIDIA with egl-wayland2's explicit-sync fix (NVIDIA/egl-wayland2#56), the renderer leaked about 3 MiB an hour. egl-wayland2 1.0.2 holds the same buffer releases where Mantle cannot reach them, so on 1.0.2 the leak remains until #56 ships.

## 0.7.4 - 2026-10-16

- Fixed: while the session was locked, the renderer could hold one CPU core at 100% until unlock. It showed after a restarted shell took the lock over, and dates from 0.1.1.
- Fixed: with `--profile` on the NVIDIA proprietary driver, the supervisor leaked one file descriptor per sample (since 0.7.1). After about 2.5 h at `--profile=10` it could not spawn processes, so the lock screen could not unlock.

## 0.7.3 - 2026-10-16

- Changed: a looping `keyframes` animation or a `delay` costs no frames while it holds one value. A blink that rests 3.6 s no longer costs a tick per refresh.
- Changed: `mantle check` prints the source line under each error that names a `file.lua:N`, indented after `| `.
- Changed: a touchpad scroll over a `scroll` container coasts to a stop after the fingers lift. It used to stop dead. Wheel notches are unchanged.
- Added: a `keyframes` entry takes `"current"` as its first frame, to start the run on the value on screen. See [Keyframes](guide/animation.md#keyframes).
- Added: `run` on a `keyframes` entry. A different value starts a new run with the same frames, even mid-run, so a counter replays an animation without removing the entry and adding it back.
- Added: `settled = settled("name")` on any node gives a read-only signal. It is `false` while an `animate` tween on that node runs and `true` once the last one ends. Swap content when a collapse finishes instead of after a guessed `timer`.
- Added: `effect.shader.input = "desktop"` gives a shader on a `panel` box the desktop behind it, for lens and refraction effects. It captures through wlr-screencopy. Return `mantle_input` to leave a pixel, as with `"backdrop"`. See [Desktop input](guide/paint.md#desktop-input) for how it composites and what it costs.
- Added: `shape = { melt = k, parts = { .. } }` joins up to 8 rounded boxes with fillets of about `k` px. The fillets stay tangent through `animate.shape`. Paint, borders, clip, shadows, hit testing and regions follow the joined shape. See [Melt](guide/paint.md#melt).
- Added: `mantle check` warns when its surface's edge cuts off an outer shadow by 4 px or more, naming the side and the room to add. A side where a `panel` meets the output edge is exempt. The exit status is unchanged.
- Added: a warning when another node replaces an id-less child with `animate.exit` in place, which skips its exit.
- Fixed: a `compositor_blur` region that changed while the rest of the surface did not applied only at the next repaint.
- Fixed: a rotated or skewed box takes input across its rotated shape, not its upright bounding box. Clicks in the empty corners pass through.
- Fixed: `compositor_blur` follows `rotate` and skew instead of blurring the upright bounding box.
- Fixed: text in a `rotate`d, skewed or non-uniformly scaled node drew about 1 px heavier per stroke.
- Fixed: `mantle.privacy` names apps using the camera through PipeWire (browsers, Snapshot, OBS) instead of listing `pipewire`.

## 0.7.2 - 2026-10-13

- Changed: an icon name containing `/` no longer resolves through the icon theme.
- Changed: `mantle.secrets` talks to the Secret Service directly. A locked keyring shows its unlock prompt, and the store waits for it. A missing default keyring is created. `timed_out` means a service call took over 25 s, and it is final.
- Fixed: icon lookup finds `.svgz` theme icons and icons in `~/.icons`.
- Fixed: a getter, handler or callback could fail with "exceeded the 2.5ms CPU budget" for garbage collection it didn't cause.

## 0.7.1 - 2026-10-12

- Changed: a `move` or `translate` paints at whole buffer pixels, so a slide of under one pixel steps instead of gliding. Fractional positions drew glyphs differently on each driver.
- Changed: `on_hover` fires on the first pointer motion after layout moves its node under or off a still pointer. The pointer used to have to leave the node and come back.
- Changed: Tab on a lone plain `textfield` that does not hold focus focuses it. It used to reach `on_key`.
- Added: `size` in bytes on each `mantle.folders` entry. A symlink reports its target's size.
- Added: `text` `elide` accepts `"start"` (`…` then the end) and `"middle"` (start and end around a `…`, the end taking the odd grapheme). Both cut at grapheme boundaries, and `elided(name)` is true for either. Under `wrap = "word"` both act as `"end"`.
- Added: `on_key_release(key)` on any node hears a key going up whose press was offered to `on_key`, routed the same way. `key` is `{ name, text, modifiers }`. `mantle input key` sends the release after the press. See [key handlers](guide/input.md#key-handlers).
- Added: `on_double_click(rect, button, pointer, modifiers)` fires after `on_click` on a second click on the same node with the same button, within 400 ms and 4 px. The innermost node with `on_double_click` takes it, so single clicks still reach an ancestor's `on_click`. See [pointer](guide/input.md#pointer).
- Added: `on_drag` takes a fifth argument, `velocity = { x, y }`, in surface px per second over the last 100 ms of motion. On `"end"` it is the release velocity, or the last motion's when the pointer left the surface. Use it for flick scrolling. See [pointer](guide/input.md#pointer).
- Added: `image_status(name)`, bound as an image's `status`, reports the load of its `source`: `"empty"`, `"loading"`, `"ready"` with the file's own `width` and `height`, or `"failed"`. See [image_status](guide/signals.md#image_status-read-an-images-load).
- Added: `image.playing`, default `true`. `false` holds an animated GIF on its current frame (the first, if it never played) and stops redrawing it. `true` resumes from that frame. Each image node pauses on its own.
- Fixed: `elide = "end"` on one line keeps a right-to-left paragraph reading right to left when the kept head loses its first strong character (`"123 שלום"` cut to `"123…"`).
- Fixed: a panel with `exclusive_zone = "ignore"` or a fixed zone could map at a transient size first.
- Fixed: Tab on the only control, while it holds focus, shows the focus outline and reaches `on_key`. It used to be swallowed.

## 0.7.0 - 2026-10-11

### Renamed

Rename each in your config. The old name raises as unknown.

| Old | New | Why |
| :--- | :--- | :--- |
| `mantle.files`, field `folders` | `mantle.folders`, field `watched` | It lists watched folders, and `folders.folders` read badly |
| `mantle.system` | `mantle.clock` | It holds the wall and monotonic clocks, nothing else |
| `mantle.battery` `capacity` | `health` | It is full charge over design capacity; `capacity` read as the charge level |
| `mantle.storage` `files` | `contents` | The values are each file's contents, keyed by path |
| `list` `source` | `items` | It names the data; `source` is a file path on `image` and `shader` |
| `list` `itemfn` | `each` | A plain word |
| window `on_close` | `on_close_request` | The window stays open until the config hides it |
| `behind_blur` | `compositor_blur` | The compositor does the blurring |
| box `outline` (type `Outline`) | `shape` (type `Shape`) | `outline` read as CSS `outline`, which `ring` covers |
| shader uniforms `mantle_outline`, `mantle_outline_len`, `mantle_outline_point` | `mantle_shape`, `mantle_shape_len`, `mantle_shape_point` | They carry the `shape` property's points |
| node `submit` | `submits_secure` | It sends the armed secure field; `submit` read like `on_submit` |

### Changed, needs an edit

- `computed(dependencies, fn, before?)` and a capability's `:map(fn, before?)` never call `fn` with a capability's pre-push `nil`. Until every capability dependency has pushed, the derived signal holds `before` (default `nil`). Move what `fn` returned for that `nil` (`{}`, `0`, `""`) into `before` and drop the guard. Without `before` the signal reads `nil`, which breaks `#t` or arithmetic downstream. `:get()` and `on_change` are unchanged.
- `persistent_table { path, name }` becomes `persistent_table { path }`, where `path` is the file path, absolute or starting with `~/`. `name` raises as an unknown key. A relative path, one ending in `/`, or one with an empty, `.` or `..` component raises. The engine creates the parent directory.
- `mantle.clock`'s `monotonic` is `CLOCK_MONOTONIC` seconds since boot, as a fractional number. It used to be whole seconds since the capability started. `mantle.mpris`'s `position_updated_at` uses the same clock in microseconds, so divide it by `1e6` to compare.
- The internal `--detached` flag is gone and raises as an unknown argument.

### Changed, no edit needed

- A leading `~/` means `$HOME` in every path a config passes: `persistent_table { path }`, `mantle.folders:watch`/`unwatch`, `mantle.storage:open`/`set`, `mantle.notifications:set_sound`, `palette.quantize`, and the `image` `source`, `icon` `name`, `shader` `source` and `images`, `transition.shader` and `images`, `effect.shader` and `mask.source` properties.
- `persistent_table` keys read their declared `defaults` entry until `mantle.storage` pushes that file, instead of `nil`. `set(key, nil)` and a key the file lacks also read the declared default. Saves keep a symlink's link and the file's mode.
- `mantle.folders:watch` on a missing folder, or on one deleted later, waits for it to appear and lists it then. `error` holds until it does. It used to stay unwatched until a second `watch`.

### Added

- `file.read(path, on_done)` and `file.write(path, text, on_done?)` read and write whole files off the Lua thread. A write that would change nothing is skipped and reports `changed = false`. Writes land in call order, through a symlink to its target, keeping the file's mode. See [`file`](guide/scripting.md#file) and [Colour your apps](guide/app-colours.md).
- `process.capture(cmd, args, on_done)` runs a program to its end and calls `on_done(stdout, code)` with all of stdout as one string, newlines kept. It keeps the first 1 MiB and drops stderr. A signal, failed spawn or reload gives `nil, nil`.
- `palette.from_hct{ hue, chroma, tone }` and `palette.harmonize(color, source)` return `"#RRGGBB"`.
- `mantle.clock:now()` reads the monotonic clock at the call, before the first push too.
- `computed` accepts plain strings, numbers, booleans and tables among its dependencies and passes them to `fn` unchanged. A function or userdata still raises.

## 0.6.2 - 2026-10-11

- Changed: a HUP, USR1, USR2, ALRM or other terminating signal stops the shell the way SIGTERM does. The error names the signal and the sender's pid and command line. SIGINT and SIGTERM log their sender too.
- Changed: the renderer's `connection ended` line says whether the supervisor process is still running.
- Fixed: `mantle set` and `toggle` read a joined `--pid=N` or `--profile=N` after the state name as an option. It was stored as the value.
- Fixed: a notification `image-path` or `app_icon` given as a `file://` URL with escapes (`%20`) or a `localhost` host resolves. It was refused.
- Fixed: a tray item that leaves the bus while the tray starts is dropped. It could stay listed.

## 0.6.1 - 2026-10-11

- Fixed: a failed EGL surface, swap or dmabuf image call crashed the renderer. It logs `EGL error 0x…` and carries on.
- Fixed: the privacy capability could crash the supervisor on an empty camera or microphone device-event batch.
- Fixed: hot reload of a config file that could not be re-watched after a reload stopped silently. It logs a warning.

## 0.6.0 - 2026-10-10

- Breaking: config error text changed throughout. A shell that matches on `mantle.rescue.error_log` text must update.
- Breaking: `package.searchers` holds only the Lua file searcher. The C-module searchers could never load in safe mode.
- Changed: a bad value, duplicate id or unknown property on a top-level `panel`, `window`, `popup` or `lock` names the line that built it, as errors on child nodes do: ``shell.lua:2: panel: invalid value for `height`: ...``.
- Changed: an unknown property on any node reports the node, not a top-level return error or a bad `children` value: ``shell.lua:2: text: no property `contnet`; did you mean `content`?``.
- Changed: a layout error from `mantle check` or a reload leads with the line that built the failing node: ``shell.lua:9: text: invalid value for `content`: ...``. Then come the path to its parent and the surface in parentheses. A `children` entry reads `text[2]`, counting from 1 like Lua, and a lone `child` no longer shows a made-up `[0]`.
- Changed: `mantle check` puts the pass on its own last line and no longer repeats `layout:` after the pass name.
- Changed: argument and value errors read like Lua's. An error from a global function, capability action or `mantle check` leads with the `file:line` of the config call that caused it: `mantle.audio:set_volume: expects 1 argument, got 2`. A bad element inside a table argument is named. A method on an engine object names itself, as `method reveal`. A caught `pcall` keeps the caller's `file:line`, and a rejected property value of the wrong type names its type, as `string "tall"` or `nil`.
- Changed: every out-of-range value reads like `timer: ms must be within [1, 86400000], got integer 0`, unit in the subject. A float reads `number 2.5` and a whole float `number 1.0`. This covers `timer`, `interval`, `delay`, `pulse`, `loops`, gradient stops and `idle:register_threshold`.
- Changed: a config handler that raises logs where it was defined (`widgets/bar.lua:12`) and folds identical repeats into `raised again (N times)`.
- Changed: `error({...})` names the value type. A missing `require` lists config-relative paths without the C-modules line.
- Changed: a misspelt table key or choice value (`anchor = { lefft = true }`) ends with "did you mean `left`?".

## 0.5.5 - 2026-10-10

- Added: `mantle.workspaces`, `mantle.windows` and keyboard layouts on Sway, over `$SWAYSOCK`. A workspace's `id` is its name, and an Xwayland window reports its X11 class as `app_id`. Sway ignores `set_maximized` and `toggle_special`.
- Added: MangoWC support for `mantle.workspaces`, `mantle.windows` and the `mantle.keyboard` layout name. Each tag is a workspace with id `"<output>:<tag>"`.
- Fixed: `mantle.idle` reports a compositor hold taken while the seat is already idle, such as a video resumed from a phone. `inhibited` stayed false until input came and went.

## 0.5.4 - 2026-10-09

- Added: `mantle.mpris` players carry `art_url`, the cover URL as the player sent it, so a config can fetch remote artwork such as Spotify's.
- Fixed: `padding` on a `text` or `textfield` insets its glyphs, caret, links and IME cursor. They drew from the box's corner, so padded labels sat off-centre.

## 0.5.3 - 2026-10-09

- Changed: an image file rewritten in place may take up to 0.5 s to show, because Mantle checks each path for edits at most twice a second.
- Fixed: the lock screen ignores a second password submitted during the unlock animation. It used to re-run PAM and flash an error.

## 0.5.2 - 2026-10-09

- Fixed: `mantle call`, `set` and `input` fail at once when no shell is connected. They used to wait 5 s.
- Fixed: a `process.run` child printing faster than the shell reads no longer gets the shell restarted. The child waits on its pipe.
- Fixed: `mantle.bluetooth` device names are BlueZ's `Alias`. A rename shows, and a nameless device shows its address-style alias instead of an empty name.
- Fixed: a Bluetooth device's `Class` change refreshes its category.
- Fixed: `mantle.privacy` sees a camera plugged in after start or replugged.
- Fixed: `mantle.appearance` keeps its last value when the portal call fails.
- Fixed: `workspaces` and `windows` recover after niri restarts. They stayed frozen at the last value.
- Fixed: a polkit prompt that asks a visible question (OTP, username) fails instead of receiving the password.

## 0.5.1 - 2026-10-07

- Fixed: an `effect` under `animate` keeps its `backdrop.mask` while it tweens. It was dropped from the first frame on.

## 0.5.0 - 2026-10-06

- Breaking: workspace ids are strings, and `WorkspaceEntry.idx` is replaced by `number`. Treat `id`, `active_workspace`, `focused_workspace`, `windows[].workspace_id` and the `focus` and `move_to_workspace` arguments as opaque strings to pass back, never to compute with. On Hyprland a numbered workspace's id is its number (`"3"`), so `focus(tostring(n))` still creates one. `number` is what a keybind targets (niri's position on the output, Hyprland's number), and `nil` for a Hyprland named workspace.
- Changed: the engine's focus outline follows the node's `radius`, `corner_smoothing` and `outline`.
- Changed: a rounded `border` has the box's radius on its outer edge instead of half its width more.
- Changed: a card press released over a field inside it no longer clicks the card.
- Added: `ring = { width, color, offset }` on box nodes draws a stroke `offset` px outside the box (inside when negative) with a clear gap, for Material-style focus rings. It follows `radius`, `corner_smoothing` and `outline`, takes no layout space and tweens under `animate`.
- Added: double-click in a plain `textfield` selects a word and triple-click a line. Dragging or Shift+clicking afterwards extends by words or lines.
- Added: a right or middle press on a plain `textfield` calls the field's own `on_press` and, on release, its own `on_click`, never an ancestor's. Use it for right-click menus. The press focuses the field and keeps a selection it lands in. Left presses and `secure_submit` fields are unchanged.
- Added: Ctrl+X cuts a field's selection.
- Added: `focus_target(name)` gains `:cut()`, `:copy()`, `:paste()` and `:select_all()`. `has_selection(name)` is a read-only signal for a field with text selected.
- Added: `textfield` takes `multiline = true`. The draft wraps and takes newlines, and the field grows from `min_lines` to `max_lines` rows, then scrolls. `submit_key` (`"ctrl+return"` or `"return"`) picks the chord that submits. `multiline` with `secure_submit` is refused. See [Multiline](nodes/textfield.md#multiline).
- Added: `focus_target` and `autofocus` work on any focusable control, not only a plain `textfield`. `:set_text` stays textfield-only.
- Added: `focus_target(name):request()` works from `on_key` and from a field's `on_change` and `on_submit`. A request from a key callback shows the focus outline, and one from `on_click` does not.
- Added: `toplevel(id)` takes `:set_maximized(on)`, `:set_minimized()` and `:set_fullscreen(on)`, which need no press. The result arrives through `state()`.
- Added: `textfield` takes `selection = { background, foreground }`, the highlight colour and the selected glyphs' colour. The highlight is drawn as given, so tint it with alpha. Unset, the highlight stays `foreground` at 30% alpha and the glyphs keep the text colour.
- Added: [`mantle.appearance`](capabilities/appearance.md), a read-only capability for the desktop portal's appearance settings, pushed live: `color_scheme`, `accent`, `contrast` and `reduced_motion`. Without a portal every field holds its default.
- Added: `effect.backdrop.mask` takes a node `mask`'s `gradient` or `source` (and `invert`) and scales the glass's coverage, for a scroll edge or a feathered panel. Where the mask is clear the ground shows through, and between it crossfades from the ground to the blur. A `node` mask is refused.
- Added: `on_click`, `on_press`, `on_drag` and `on_wheel` take a trailing `modifiers` argument, the `{ ctrl, shift, alt, super }` table `on_key` reports, for Ctrl-click, Shift-click and Shift-drag. It reads all false while none of the shell's surfaces has keyboard focus.
- Fixed: `on_drag`'s `rect` is the node's current box on every call, not its box at the press. `rect.x + pointer.x` stays the surface position when the node moves under its own drag (a splitter).
- Fixed: Hyprland named workspaces (`workspace = "name:chat"`) are listed in `mantle.workspaces` and `mantle.windows` after the numbered ones instead of dropped, and `focus` reaches them (issue #1).

## 0.4.0 - 2026-10-05

- Breaking: `content_blur` and `backdrop_blur` are replaced by one `effect` table, `{ blur, backdrop = { blur } }`, like CSS `filter` and `backdrop-filter`. `content_blur = 4, backdrop_blur = 8` becomes `effect = { blur = 4, backdrop = { blur = 8 } }`, and `animate = { content_blur = 200 }` becomes `animate = { effect = 200 }`. Each blur is a sigma in `[0, 8192]` and bindable. Only box kinds take `backdrop`. Unknown keys are refused with the accepted ones listed. `animate.effect` tweens both blurs, and a key only one side sets tweens from or to `0`.
- Breaking: `textfield.on_navigate` is removed. The field's own `on_key` hears the same keys, and so do its ancestors'. `on_navigate = function(k) if k == "down" then ... end end` becomes `on_key = function(key) if key.name == "Down" then ... end end`. Key names become keysym names: `"up"`, `"down"`, `"left"`, `"right"`, `"page_up"`, `"page_down"`, `"tab"` and `"backtab"` become `"Up"`, `"Down"`, `"Left"`, `"Right"`, `"Page_Up"`, `"Page_Down"`, `"Tab"` and `"ISO_Left_Tab"`. Left and Right still arrive only when the caret cannot move and Shift is up. A key repeats only if an `on_key` handler hears it.
- Breaking: `textfield.caret_color` is replaced by `caret = { color, width, height, radius }`. `caret_color = c` becomes `caret = { color = c }`. See [textfield](nodes/textfield.md#properties) for each key's default.
- Changed: `shadows` takes up to 16 layers, up from 8.
- Added: box kinds take `outline = { commands = { .. } }` in place of `radius`, any shape as one closed contour of `path` commands: a popover with its arrow, a speech bubble, a tab joined to its panel. A coordinate is px, `"NN%"` of the box or `{ from = "right", px = -12 }`, so the shape follows the box's size and may reach past it. Fill, border (one width and colour), shadows, inset shadows, `clip = "rounded"`, `mask`, `effect.backdrop`, `mantle_sdf`, hit testing and `behind_blur` follow it. `animate.outline` tweens point by point between lists of the same commands, springs included, and snaps otherwise. 0.7.0 renames it `shape`.
- Added: `path` commands take `{ op = "corner", points = { x, y }, radius = r, corner_smoothing = s }`, which rounds the turn at one point as a continuous corner.
- Added: `effect.shader` takes `progress` (`[-8192, 8192]`, default `0`), which becomes `u_progress` as on a `shader` node. `animate = { effect = .. }` tweens it, keyframes and `loops = "infinite"` included, so a content or backdrop shader animates without Lua running per frame. The rest of the `shader` table snaps to the target.
- Added: `focus_visible(name)`, a read-only signal like `focused(name)`, bound as a node's `focus_visible`. It is `true` while the node or one inside it holds focus that Tab, Shift+Tab or an assistive-technology action moved there (CSS `:focus-visible`). A press, `autofocus` or `focus_target(name):request()` makes it `false`. `focus_ring = false` does not affect it, so a custom ring bound to it stays hidden after a mouse click.
- Added: `window.geometry_inset` adds a band around a client-decorated window's frame for its shadow and rounded corners. The compositor sizes, tiles and snaps by the frame alone. Bind it to `toplevel(id):state()` to drop the band when maximized, fullscreen or tiled. See [Client-side decoration](surfaces/window.md#client-side-decoration).
- Added: `shader`, `effect.shader` and `transition.shader` take `images = { name = "/abs/path.png" }`, up to 8 `.png`, `.jpg`, `.jpeg` or `.webp` files for the `.frag` to sample: a normal map, a noise texture or a LUT. Each entry declares `uniform sampler2D name` and `uniform vec2 name_size`. Changing a file reloads it. See [Images](nodes/shader.md#images) for naming rules and sampling.
- Added: `toplevel(id):state()`, a read-only signal of a `window`'s configure state: `activated`, `maximized`, `fullscreen`, `resizing`, `tiled`, `bounds`, `capabilities` and `decoration`. It returns to its defaults when the window closes. See [Window state](surfaces/window.md#window-state).
- Added: `window.decorations` picks who draws the frame, `"server"` (the default, as before) or `"client"`. A reload that changes it asks the compositor again.
- Added: `blend` sets a CSS `mix-blend-mode` (`"multiply"`, `"screen"`, `"plus_lighter"` and more; default `"normal"`) on a node, a `background` layer (`{ fill = .., blend = .. }`) or a `shadows` layer. It composites onto what the surface painted under it, never the desktop. A node's blend applies after every `effect` filter and takes its shadows with it. `blend` snaps under `animate`. See [Blend modes](guide/paint.md#blend-modes).
- Added: `effect.shader` takes `input = "backdrop"` on box kinds. The program reads what the surface painted under the box through `mantle_input`, and the `effect.backdrop` copy through `mantle_input_blurred`. Its output replaces that area before the node paints, mixed with the original by the node's `opacity`. Return `mantle_input(uv)` to leave a pixel unchanged. See [Backdrop input](guide/paint.md#backdrop-input).
- Added: a `shadows` layer with `inset = true` works like CSS `box-shadow: inset`. It shades the inside of the padding box with the same `color`, `blur`, `offset` and `spread`, above the background and under the children and border. It needs `shadow_mode = "box"` and a box kind. See [Inset shadows](guide/paint.md#inset-shadows).
- Added: `textfield.escape` picks what Escape does: `"clear"` (the default, as before), `"blur"` or `"pass"`. `"blur"` keeps the draft, leaves the field and calls `on_cancel(false)`. `"pass"` keeps the draft and focus, and Escape goes up through `on_key`, then `on_escape`. A `secure_submit` field ignores it.
- Added: `on_key(key)` on any node or surface hears key presses and repeats, for custom controls. `key` is `{ name, text, modifiers = { ctrl, shift, alt, super }, repeat }`, with `name` an xkb keysym name (`"Down"`, `"Return"`, `"a"`). A key goes to the focused node, each ancestor, then the surface, and a handler returning `true` stops it. A focused `textfield` keeps the keys it edits with and passes the rest up. A named node with `on_key` takes keyboard focus. See [key handlers](guide/input.md#key-handlers).
- Added: `pointer(name)`, a read-only signal of the pointer's `{ x, y }` in logical pixels from a node's top-left corner while the pointer is over the node or its children, `nil` otherwise. Bind it as a node's `pointer`. It costs nothing while unread.
- Added: `mantle [-c DIR] input <surface> move | press | release | leave | click | drag | wheel | key | type` injects pointer and keyboard input into one surface of a running config, for testing. Lock surfaces and `secure_submit` fields refuse it. See [Injecting input](guide/cli.md#injecting-input).
- Added: `background` takes a list of up to 16 layers, first on top, like CSS multiple backgrounds. Each is a colour, a gradient or `{ fill = .. }`. `animate.background` tweens colour layers pairwise and fades in one a side lacks. Gradient layers snap.
- Added: `textfield` takes `font`, `font_weight`, `italic`, `letter_spacing`, `line_height` and `font_variations`, with `text`'s ranges and defaults. The caret, the selection and IME placement follow the metrics. An unset `height` is `font_size * line_height`.
- Added: `wrap = true` on a `row` or `column` flows children onto new lines, like CSS `flex-wrap`. `line_spacing` sets the gap between lines. `wrap` with `scroll` is refused. See [Wrapping](nodes/row-column.md#wrapping).
- Added: `homogeneous = true` on a `row` or `column` gives every visible child one equal slot along the main axis, like GTK's `homogeneous`. See [Equal slots](nodes/row-column.md#equal-slots).
- Added: `toplevel(id)` returns a handle for a `window`'s own frame: `:move()`, `:resize(edge)` and `:show_menu()`. They work only from an `on_press` or an `on_drag` `"start"`. Anywhere else they warn and send nothing. See [Custom title bar](surfaces/window.md#custom-title-bar).
- Added: `on_press(rect, button, pointer)` fires on any node at press time for the left, right and middle buttons, before `on_click`. A press on a `textfield` does not call it.
- Added: `border_color` takes a gradient table, `{ gradient = "linear" | "radial" | "conic", angle, stops }` as `background` does, painted along the whole outline. A gradient per edge is refused, and a gradient border snaps under `animate`.
- Added: `effect.shader = { source, input, params, padding }` runs a fragment shader over a node's painted subtree, which a `shader` node cannot read. The `.frag` reads the subtree through `mantle_input(uv)` and the distance to the node's outline through `mantle_sdf(p)`. `padding` (`[0, 512]` px) lets it read and draw past the box. Saving the file recompiles it, and one that fails to build leaves the node as painted. See [Shader effects](guide/paint.md#shader-effects).
- Added: `corner_smoothing`, `0` to `1`, gives box kinds and `image` continuous corners like Figma's corner smoothing. `radius = 24, corner_smoothing = 0.6` is close to iOS, and `0` is the circular arc as before. `animate` tweens it. See [Continuous corners](guide/paint.md#continuous-corners).
- Added: `effect` takes the CSS colour filters `saturate`, `brightness` and `contrast`, each in `[0, 8]` with `1` off, on the node and in `backdrop` (`effect = { backdrop = { blur = 45, saturate = 2 } }`). They apply after the blur, are bindable, and `animate.effect` tweens them.
- Fixed: `text` and `textfield` glyphs that run past a tight `line_height` (descenders below the line box) are no longer cut flat at it. `line_height` sets layout only, and an ancestor's `clip` still cuts the ink.

## 0.3.0 - 2026-10-05

- Breaking: `clip` defaults to `"none"`, like CSS `overflow: visible`. Children, their shadows and their transforms paint and take the pointer past a box that does not set it. A scrolling `row`, `column` or `list`, a surface and a box with a `mask` still cut to the box. Add `clip = "box"` where a box must cut, such as a button holding a ripple or a fixed-width `rect` holding a long `text`.
- Breaking: `shadow_color`, `shadow_blur`, `shadow_offset` and `shadow_spread` are replaced by `shadows`, a list of `{ color, blur, offset, spread }` layers like CSS `box-shadow: a, b`. Wrap the old four in one layer: `shadow_blur = 8, shadow_offset = { y = 2 }` becomes `shadows = { { blur = 8, offset = { y = 2 } } }`, and `animate = { shadow_blur = 200 }` becomes `animate = { shadows = 200 }`. The first layer is on top, up to 8. Each field is bindable, and `animate.shadows` tweens layer by layer.
- Changed: `palette.quantize` uses Material's Celebi quantizer instead of median cut, so the same image gives different swatches (colours and `share`s). `opts.method = "wu"` picks Wu alone.
- Changed: a parent's `clip` stays put when a child moves with `translate`, `scale` or `rotate`. A child that transforms past a clipping parent's box is cut at the box.
- Changed: an invalid property value (out of range, wrong type, bad colour, malformed table) no longer freezes its surface at startup or in a live update. The node uses that property's default and the rest applies. The error is logged and held in `mantle.rescue` until the value is fixed. A reload and `mantle check` still refuse it.
- Changed: a node that fails a live update or the startup apply (a raising getter, a malformed `children`) freezes only its own surface, which keeps its last applied tree. The other surfaces keep updating, an error banner drawn from `mantle.rescue` included. The failure is logged as an error, once until its message changes. A reload that fails anywhere is still refused whole.
- Changed: `on_click` and `on_drag` measure `pointer` in the node's own untransformed box, so a translated, scaled or rotated node reports coordinates within its size.
- Changed: each `textfield` keeps its own draft. Moving focus to another field, with Tab or a click, no longer discards the text of the one you left. A draft goes when its node leaves the tree.
- Changed: `textfield.caret_color` colours the caret, not the selection highlight. It defaults to `foreground`, as before.
- Changed: a `textfield` without `height` is one line of `font_size` tall instead of 0 px, so its placeholder shows. `width` is still required.
- Changed: a stacking parent whose size is fixed or capped below its largest child gives every child its content box, so a smaller child no longer centres in the larger one's width.
- Changed: a `text` or `icon` capped by `max_width` or `max_height` sizes its content-sized parent at the cap instead of its full content, so an elided title in a content-sized `row` stays centred.
- Changed: `battery.capacity` reports battery health: full charge as a percent of the design capacity, `nil` when UPower does not know it.
- Changed: the wheel stops at the end of the content the last layout measured, so a `map` of a `scroll` signal runs once per wheel event at an end instead of twice.
- Changed: an `icon` with `foreground` recolours every shape of a `-symbolic` icon that never uses `currentColor`, as GTK does, so themes that hard-code symbolic colours (Tela) follow it. Icons that use `currentColor` keep their accents, and full-colour icons are unchanged.
- Changed: images scale down with a bilinear filter instead of box sampling. The result is closer to the source, and a 4K wallpaper scales to 2133x1200 in 8.5 ms instead of 75 ms.
- Added: `path.trim_axis = "x"` makes `trim_start` and `trim_end` fractions of the node's width. The stroke keeps what lies inside that band, cut at its edges with `stroke_cap` on every cut end.
- Added: `path.shift` moves the geometry inside the node before trimming. Animate it to scroll a shape through a fixed window.
- Added: a `keyframes` entry, or one frame, takes `spring = { stiffness, damping }` in place of `easing`. The segment springs from rest in real time and lands on its frame when its `duration` ends.
- Added: `textfield.initial_text` (string or signal) seeds a plain field's draft once, when the field enters the tree, with the caret at the end. Later changes are ignored, and a changed `id` or `key` is a new field. `autofocus` resets the draft to `initial_text` (`""` when unset) and calls `on_change` with it. It is refused with `secure_submit`. See [textfield](nodes/textfield.md#properties).
- Added: `scroll(name):scroll_to(offset)` and `:scroll_by(delta)` move a scroll offset from Lua, clamped to the content and eased under `animate.scroll`. `scroll_by` adds to where a run is headed, so repeated arrow clicks add up. A request waits while its container is hidden, and the next pass drops one when no container holds the signal.
- Added: `animate.scroll` on a scrolling `row`, `column` or `list` eases each mouse-wheel notch toward a target that stops at the ends. The `scroll` signal holds the offset on screen each frame, so its readers reflow continuously. `:reveal` eases the same way. Touchpads, high-resolution wheels and `reset_on_close` still move it at once.
- Added: a signal may sit inside a property table, such as `margin = { top = sig }`, a gradient stop's colour, an `animate` entry or a text run's flag, and is read again once it is written. `children`, a `list`'s `source`, structural fields such as a panel's `anchor`, tables with a metatable and tables a signal returns still refuse one.
- Added: `textfield.disabled` keeps a field drawn but out of keyboard focus (Tab, press, `autofocus`, `focus_target`).
- Added: `textfield.max_length` caps the draft in grapheme clusters for typing, paste, IME and `set_text`, `secure_submit` fields included.
- Added: `image.radius` rounds the picture's corners with no clipping wrapper, as a number or a per-corner table like `rect.radius`. It rounds what shows, so `fit = "contain"` rounds the fitted picture.
- Added: `path` takes `stroke_cap` (`"butt"`, `"round"`, `"square"`), `stroke_join` (`"miter"`, `"round"`, `"bevel"`), and `trim_start`/`trim_end`, which stroke only that fraction of the path's length and animate like any number.
- Added: `focus_target(name):set_text(text)` prefills or clears the draft of every plain textfield with that `focus_target`, hidden and disabled ones too. It calls no `on_change` and never touches a `secure_submit` field.
- Added: `textfield.placeholder_color` colours the placeholder. It defaults to `foreground`, as before.
- Added: `text` takes `font_variations`, a table of OpenType axis tags to values such as `{ FILL = 1, GRAD = 0, opsz = 24 }`, for variable fonts like Material Symbols. An explicit `wght` overrides `font_weight`.
- Added: `on_escape()` on `panel`, `window` and `popup` fires on Escape when the surface has the keyboard and no focused field took it, so a dialog or menu without a field can close. A field with text or `on_cancel` keeps Escape.
- Added: `palette.hct(color)` returns a colour's `{ hue, chroma, tone }` in HCT, so a config can apply its own seed rule. Each `palette.score` seed is one input swatch's colour.
- Added: `palette.scheme(seed, opts?)` returns the 49 Material 3 colour roles for a seed, with `dark`, `variant` and `contrast` options.
- Added: `palette.score(swatches)` ranks `palette.quantize` swatches into seed colours as Material 3 does.
- Added: `animate.width` and `animate.height` ease a content-sized axis. When a label changes, the box grows from the size on screen to the new content size, and siblings follow. Only eased entries animate it. Springs and keyframes snap.
- Added: `radius` takes per-corner values, `{ top_left, top_right, bottom_right, bottom_left }`, which `animate` tweens. Corners too big for a side shrink together, as in CSS. A shadow rounds by the mean corner.
- Added: `hittable = false` lets the pointer through a node and its descendants to what is underneath. A descendant's `hittable = true` takes it back.
- Added: `on_click` takes the pointer as a third argument, `{ x, y }` in node-local coordinates like `on_drag`'s. A keyboard activation passes the node's centre.
- Fixed: a `map` of a `scroll` signal kept a stale offset when layout clamped it (a wheel past either end) or a `:reveal` moved it, so offset-sized children jumped at the ends. It lays out again in the same frame.
- Fixed: a `text` whose `content` runs table or `font_variations` table was edited in place and set again kept its old size and glyphs. It re-measures.
- Fixed: `audio` recovers when PipeWire restarts or starts after Mantle. While PipeWire is down, `audio` reads as a machine with no audio hardware and `privacy` clears its microphone and screencast users.
- Fixed: `network` rebinds its devices when NetworkManager restarts, so `wifi_devices` and wired state drop the old daemon's values.
- Fixed: the Bluetooth pairing agent rejects calls from anyone but bluetoothd.
- Fixed: `brightness` picks up a backlight that appears after startup, such as on a dock or a hybrid GPU.

## 0.2.0 - 2026-10-04

- Breaking: an omitted `panel` width or height fills the configured root axis when both opposite edges are anchored. To keep a deliberately narrow root, wrap its content in a sized `child` and move its background there.
- Breaking: every engine-defined string enum is lowercase snake_case, and old spellings are refused: `align_h = "center"`, `width = "fill"`, `layer = "top"`, `keyboard_interactivity = "on_demand"`, `easing = "in_out_quad"`, `loops = "infinite"`, `constraint_adjustment = { "flip_y", "slide_x" }`, `exclusive_zone = "ignore"`, gradients `"linear"`/`"radial"`/`"conic"`. Capability values follow the same rule: `battery.state` (`"fully_charged"`, `"pending_charge"`, ...), mpris `play_state` (`"playing"`), `loop_status` and `set_loop_status` (`"none"`, `"track"`, `"playlist"`). POSIX signal names and SVG path ops keep their case.
- Breaking: panel `output` keywords are `"all"` and `"active"`. `"All"` names a connector and logs that none is connected.
- Breaking: `tray.items[].status` is `"active"`, `"passive"` or `"needs_attention"`. An item that sends another value, or none, reads `"active"`.
- Breaking: `panel`'s `monitor` is renamed `output` and `exclusive` is renamed `exclusive_zone`, with the same values.
- Breaking: `margin` on a `window`, `popup` or `lock` root, and `align_h`/`align_v` on any surface root, are refused as unknown properties instead of ignored. Set them on the child. `animate` on a `lock` refuses `width`, `height` and `visible`, which a lock already refuses.
- Breaking: node property `blur` becomes `behind_blur`. `focus(name)` becomes `focus_target(name)`, and the textfield property `focus` becomes `focus_target`.
- Breaking: every volume is a percent. `audio.volume` (0 to 150), `audio.source_volume`, `apps[].volume` and mpris `players[].volume` read `100` for 100%, and `set_volume`, `set_source_volume`, `set_app_volume` and `mantle.mpris:set_volume` take the same scale. Multiply old fractions by 100.
- Breaking: `mantle.mpris:set_loop_status` takes `"none"|"track"|"playlist"` and raises on anything else. `players[].loop_status` is `nil` instead of `""` when unreported, and `play_state` reads `"stopped"` instead of `""` before its first reading.
- Breaking: `mantle.tray:scroll` raises on an orientation other than `"vertical"` or `"horizontal"`.
- Breaking: unknown values are `nil` instead of `-1`: `sysinfo.temp_gpu`, bluetooth connected-device `battery`, and mpris `position`, `length` and track-list `length`. `network.ethernet_speed` is `nil` instead of `0` when unknown or no wired device is active.
- Breaking: `keyboard.backlight_pct` is renamed `backlight_percent`, `nil` without a readable backlight. `workspaces.active_client` fields `class`, `is_floating` and `is_fullscreen` are renamed `app_id`, `floating` and `fullscreen`, matching `windows` entries.
- Breaking: `mantle.updates.count` and the bluetooth `DiscoveredDevice.paired` field are removed. Use `#updates.packages`. A discovered device is never paired.
- Breaking: list properties such as popup `constraint_adjustment` and text `content` runs reject a list with a `nil` hole or named keys. Entries after a hole used to be dropped.
- Breaking: `dofile` and `loadfile` are unavailable in configs, because their synchronous file reads can stall the renderer. Use `require` for Lua modules or `process.run` for other files.
- Breaking: with two or more focusable controls on a surface, Tab moves focus and no longer reaches a textfield's `on_navigate("tab")`.
- Breaking: a `path` subpath is solid regardless of winding, so an inner subpath drawn in the opposite direction no longer cuts a hole. Mark it with `hole = true` on its first command.
- Changed: `mantle.power:set_profile` warns and sends nothing for a name not in `profiles`.
- Changed: surfaces paint at their output's compositor scale, fractional included, so text and images are sharp on HiDPI displays. Sizes stay in logical pixels. A `shader`'s `size` uniform stays logical while `gl_FragCoord` counts buffer pixels.
- Changed: a resized `image` with `async` keeps drawing its previous size, scaled, until the new size decodes, instead of blanking. A changed `source_blur`, or a changed `source` without `retain`, still blanks.
- Changed: stubs give `panel`, `window`, `popup` and `lock` a `Surface` return type and node constructors a `Node` one, so a surface used as a child is a type error.
- Added: `network.vpns` lists saved NetworkManager VPN and WireGuard profiles with `active` and `activating`. `connect_vpn(uuid)` and `disconnect_vpn(uuid)` toggle one, and `vpn_error` reports a failed activation.
- Added: a NetworkManager secret agent raises `vpn_secret` when an activation needs secrets. Answer it with `secure_submit = { capability = "network", action = "vpn_secret", name = request.id .. "/" .. field }` fields, or `cancel_vpn_secret()`.
- Added: `workspaces` and `windows` entries have `urgent`. niri reports it as set. Hyprland sets it on an `urgent` event and clears it when the window gains focus or closes. It is always `false` on wlr-foreign-toplevel.
- Added: a `radio` capability. `mantle.radio.radios` lists each rfkill kind with `soft_blocked` and `hard_blocked`, and `set_blocked(kind, blocked)` and `set_all_blocked(blocked)` write `/dev/rfkill`.
- Added: Bluetooth `pairing_request` has an `id` and supports `"pin_entry"` and `"passkey_entry"`. Answer these with `secure_submit = { capability = "bluetooth", action = "pair", name = request.id .. "/" .. request.mac }`.
- Added: `network.wifi_devices` lists Wi-Fi interfaces by name. `scan_device`, `connect_device` and `disconnect_wifi_device` target one. Flat join fields describe that join, while other flat Wi-Fi fields and the old actions use the primary interface.
- Added: plain `textfield` supports Ctrl+Z undo and Ctrl+Shift+Z and Ctrl+Y redo, with `on_change` for restored drafts.
- Added: plain `textfield` composes through text-input-v3 where available. Preedit stays local until commit. Secure fields do not use an input method.
- Added: `animate.move` eases a matched node from its previous painted position to its new layout position, without moving siblings or running Lua each frame. Give items that can change order a stable `id` or list `key`.
- Added: `audio.sinks[]` and `audio.sources[]` report per-channel `index`, `position` and percent `volume`. `set_sink_channel_volume` and `set_source_channel_volume` set one channel without changing the others.
- Added: `battery.peripherals` lists UPower devices outside the system supply, with charge percentage or coarse level when reported.
- Added: `json.encode(value)` returns compact JSON with sorted keys. It raises on functions, userdata, cycles, NaN, infinity, nesting past 127, over 2^20 values, arrays more than half holes and a decoded array given a named key.
- Added: `interval(ms, callback)`, a repeating timer with `timer`'s range, `cancel` and per-evaluation lifetime.
- Added: `process.run` and `process.detach` accept `nil` for `args`.
- Added: `accessible_name` makes clickable nodes keyboard focusable and names them for screen readers. Tab and Shift+Tab traverse controls, and Enter and Space activate them. Mantle exposes the resolved scene through AT-SPI, with secure field values withheld.
- Added: the engine outlines a control only when Tab or an assistive-technology action focused it. `focus_ring = false` turns the outline off. `focused(name)`, bound as a node's `focused`, reports focus within a node for custom styles.
- Added: `path` `commands` tween point by point under `animate` between lists with the same ops and `hole` flags, `keyframes` included, so shapes morph without Lua per frame. Any other change still snaps.
- Added: `path` `A` draws a circular arc from centre, radius, start and sweep in degrees. `hole = true` on a subpath's first command cuts it out of the fill.
- Added: a list of up to 4096 numbers in `shader` and `transition` `params` fills a `float` or `vec2`-`vec4` uniform array, enough for a 256-bar visualizer.
- Added: `idle` `on_resume` receives `"input"`, `"activity"` or `"inhibitor"`, so a config can wake displays only for input while stopping idle stages for other resumes.
- Fixed: input regions, text links and pointer cursors follow ancestor transforms. Canvas `Frame.transform` composes nested transforms.
- Fixed: a per-edge `border_width` or `border_color` on a rounded box, and any border on a `corner_shape = "scoop"` box, drew as four straight rectangles with square corners. Borders follow the corners, and where two edges meet the colour change sits on the corner in proportion to their widths, as in CSS.
- Fixed: Bluetooth switches to a present adapter when the tracked adapter is removed.

## 0.1.0 - 2026-10-01

First release. Mantle is an engine for Wayland desktop shells declared in Lua. It ships no shell of
its own beyond the one-clock starter bar.

- Added: [surfaces](surfaces/index.md): panels, popups, windows and lock screens.
- Added: [nodes](nodes/index.md): rects, rows, columns, text, text fields, images, icons, lists,
  paths, shaders and capture.
- Added: [capabilities](capabilities/index.md): 24 desktop services, among them audio, network,
  Bluetooth, notifications, tray, MPRIS, workspaces, idle, updates and secrets.
- Added: [signals](guide/signals.md) update widgets when values change. Saving the config reloads
  the shell.
- Added: `mantle check` catches Lua and layout errors before a run. `mantle init` sets up LuaLS
  completion and type checking.
- Added: packages for Ubuntu 26.04+ (`.deb`) and Fedora 44+ (`.rpm`), and an x86_64 tarball
  ([installation](guide/installation.md)).
