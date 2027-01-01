```lua
rect {
    width = 8,
    height = 8,
    radius = 4,
    background = "#F38BA8",
    visible = mantle.privacy:map(function(privacy)
        return #privacy.microphone_users > 0 or #privacy.camera_users > 0
    end, false),
}
```

<!-- reference -->

## Backend

| Source | Feeds |
| :--- | :--- |
| Running `Stream/Input/Audio` PipeWire nodes | `microphone_users` |
| Running `Stream/Output/Video` and portal `Video/Source` PipeWire nodes | `screencast_users` |
| niri's list of screen casts, except PipeWire ones, a desktop portal's and Mantle's own window previews | `screencast_users`, named by process. Apps using ext-image-copy-capture, such as `wl-mirror` and `wayvnc`, need niri 26.12 |
| Running `Stream/Input/Video` PipeWire nodes linked to a camera `Video/Source` | `camera_users`, named by the app. A viewer of a screen-share source is not counted |
| `/proc/*/fd` links to a `/dev/videoN`, rescanned on each inotify open or close of the device | `camera_users` for apps using V4L2 directly. The PipeWire daemon is skipped, since it holds the device for the apps above |

The PipeWire half shares [`audio`'s thread](audio.md#backend). `privacy` pushes its first `/proc`
scan as soon as it starts. While PipeWire is down, or before it first answers, the microphone list
is empty, `screencast_users` holds only what niri reports, and cameras used through PipeWire are
missing; all refill when it reconnects.

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `wf-recorder` never shows in `screencast_users` | It bypasses PipeWire, and only niri says who captures that way. On other compositors only portal screen captures appear |
| `gpu-screen-recorder -w screen` never shows, even on niri | It reads the screen from the kernel, so no compositor knows |
| `grim` never shows, even on niri | niri reports an app only from its second frame, and not at all when it uses wlr-screencopy without damage tracking |
