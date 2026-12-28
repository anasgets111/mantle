```lua
-- `~/` also works; `watched` is keyed by the expanded path
local folder = (os.getenv("HOME") or "") .. "/Pictures/Wallpapers"
mantle.folders:watch(folder, { "jpg", "png" })

return list {
    items = mantle.folders:map(function(folders)
        local listing = folders.watched[folder]
        return listing and listing.entries or {}
    end),
    key = function(entry) return entry.path end,
    each = function(entry)
        return text { content = entry.name }
    end,
}
```

<!-- reference -->

## Backend

One inotify watch on the folder, and one on the directory of each symlink in its path; subfolders are
neither listed nor watched. A drive mounted on the path is noticed too. Call `watch` at top level: a
new generation drops every watch so the next evaluation asks again, an in-place reload stops watches
the new evaluation does not declare, including watches added from handlers. Repeating `watch` with the same `extensions` keeps the listing without re-listing.

A missing folder is watched through its nearest existing ancestor: `ready` is `true` with `error`
set until the folder appears, then it lists with `error` cleared. A watched folder that is deleted
or moved away does the same, and lists again when it comes back.

A symlink on the path is followed when it is pointed elsewhere, and a folder on a drive lists once the
drive is mounted. Renaming a parent folder is not noticed: `unwatch`, then `watch` again.

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `watched["~/Pictures"]` is `nil` after `watch("~/Pictures")` | `watched` is keyed by the expanded absolute path: `watched[os.getenv("HOME") .. "/Pictures"]` |
| `watched[path]` is `nil` after a `watch` | The key drops trailing slashes: `watch("/walls/")` lands at `watched["/walls"]` |
| `error` is set but the folder exists | It is set while the folder is missing and clears on the next listing, up to 200 ms after the folder appears |

See also: [`file.read`](../guide/scripting.md#file) to read a file's contents.
