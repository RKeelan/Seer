# Seer

[![CI](https://github.com/RKeelan/Seer/actions/workflows/ci.yml/badge.svg)](https://github.com/RKeelan/Seer/actions/workflows/ci.yml)

Seer is a fast image viewer for Windows. It shows only the images you open or paste, in one window, and agents can drive it from the command line and read back what you mark.

![An image in Seer, with a mark and its note, and the strip of open images below](docs/viewer.png)

## Using Seer

Seer runs on Windows 11, x64. It is two programs: `seerw.exe` is the viewer, which owns the window, and `seer.exe` is the command line that drives it.

### Installing

Download the zip from the latest [release](https://github.com/RKeelan/Seer/releases), unzip it anywhere, and run `.\seer install` in a terminal in that directory. It installs Seer for the current user, without administrator rights:

- It copies both programs to `%LOCALAPPDATA%\Programs\Seer` and adds that directory to your `PATH`, so terminals opened afterwards find `seer`.
- It adds Seer to Explorer's Open with menu for every image type it reads except SVG, to the Start menu, and to Settings > Apps > Installed apps.
- It never makes Seer the default for any type. To do that, use Settings > Apps > Default apps, or Open with > Choose another app.

The unzipped directory can then be deleted. To upgrade, install the new version the same way. This works while the viewer is running, but the viewer keeps its old version until it is next started. To remove Seer, uninstall it from Installed apps or run `seer uninstall`.

### Opening images

Double-click an image in Explorer, or select several and press Enter, once Seer is the default app for their type. Images selected together open in the folder's order. From a terminal, `seerw <files…>` opens images; `--no-activate` shows the window without taking the focus.

- However images arrive, they join the one window. Opening an image that is already there selects it.
- Started with no images, from the Start menu or as `seerw` alone, the viewer reopens the images that were open when it was last closed, in their groups, with the same one selected. Images whose files are gone, and pasted images, are left out. `--no-restore` starts it empty. Started with images, it opens only those. Marks, zoom and rotation are not kept.
- A folder given to `seerw` or `seer open` stands for the images directly in it, in the order Explorer sorts them by name. Subfolders are left out, and so are images added to the folder later.
- The images either side of the one shown are decoded ahead, so moving to one shows it at once.
- With more than one image open, a strip of thumbnails runs along the bottom of the window, with each group bracketed under its name. Click a thumbnail to show its image, or point at it for a close button. Drag the strip, or turn the wheel over it, to scroll it. Shift+click and Ctrl+click select several, for `G` to group.
- When an open image's file changes, Seer reloads it, keeping the zoom, position, rotation and marks. A deleted file stays open, showing its last image. Seer never stops another program from writing or deleting a file.
- The window follows Windows' light or dark setting for apps.

### Formats

Seer reads JPEG, PNG, BMP, TIFF, ICO, JPEG XR, GIF and SVG, plus WebP, HEIC, AVIF and JPEG XL when their codec extensions from the Microsoft Store are installed. An image whose codec is missing shows a message naming the extension to install. EXIF orientation is honoured, animated GIFs play while they are shown, and SVG files stay sharp at any zoom.

- Colours are treated as sRGB, and embedded colour profiles are ignored.
- SVG is drawn as Direct2D's SVG support draws it: no `<text>` elements, and only some of CSS.

### Keys and mouse

`?` or F1 shows a list of the keys in the viewer. Zooming and panning follow Paint.NET's controls.

- Arrow keys, Page Up, Page Down: previous or next image. Home and End: first or last.
- Ctrl+wheel, touchpad pinch, Ctrl+`+` and Ctrl+`-`: zoom. From 400% up, pixels are drawn as sharp squares. A pinch on a touchscreen does nothing.
- Ctrl+B: fit to the window, never enlarging a small image. Pressed again, it returns to the zoom and position from before. Ctrl+0: show at 100%.
- Wheel: scroll up and down. Shift+wheel, or tilting the wheel: scroll left and right.
- Drag with the left or middle button, or with Space held, any button: pan. Space with an arrow key scrolls that way, and Space+Ctrl with an arrow key ten times as far.
- `R`, Shift+`R`: turn the view clockwise or anticlockwise. The file is never changed.
- Delete, Ctrl+W: close the image. With a mark selected, Delete removes the mark.
- Ctrl+C: copy the image at full resolution, or with a mark selected, the part it covers, with any transparency.
- Ctrl+V: open a copy of the image or files on the clipboard, such as a screenshot from Win+Shift+S. The copy is temporary: closing the image or the viewer deletes it. The original is never touched.
- Drag with the right button: draw a mark, then type its note. Enter keeps the mark and Escape discards it. `M` toggles mark mode, in which the left button draws too.
- Click a mark or its note: select it. Double-click or F2: edit the note.
- Ctrl+Enter: finish marking, which answers an agent waiting on `seer marks --wait`. While one waits, a banner says so, and its Done button does the same.
- `G`: put the selected thumbnails' images, or the shown image, in a new group.
- `C`: compare the images in the shown image's group side by side, with one shared zoom, pan and rotation. Click a tile to select it.
- `S`: in compare view, switch between that and a split view of the image and the next in its group, with a divider you can drag.

![A group of four images in compare view, each with its caption beneath](docs/compare.png)

### The command line

There is one viewer window, and these commands act on it. `seer.exe` talks to the viewer over a named pipe that only the current user can open. `seer --help` and `seer <command> --help` describe the options.

- `seer open [--group G] [--caption C]… [--compare] [--activate] <files…>` adds images, starting the viewer if none is running, and reports the id given to each. Without `--activate` the window does not take the focus. The nth `--caption` belongs to the nth file.
- `seer paste [--group G] [--caption C] [--activate]` opens a copy of what is on the clipboard, as Ctrl+V does, and reports it as `open` does. An agent can ask the user to take a screenshot and then open it this way.
- `seer list` reports the open images, which one is selected, the zoom, the visible region and whether compare view is on. An image's `state` is `loading`, `preview` (the full-resolution decode is still to come), `loaded` or `failed`. Images far from the one shown stay `loading` until it is near them. `missing` means the file was deleted.
- `seer close <id or path>…` removes images, and `seer close --all` removes them all. Naming an image that is not open is not an error: it is reported in `not_found`.
- `seer clear <group>` removes a group's images.
- `seer marks [--wait] [--timeout <seconds>] [--clear]` reports the marks the user has drawn. Each rectangle is in the image's own pixels, whatever the zoom and rotation. `--wait` answers only once the user presses Ctrl+Enter, and `--clear` removes the marks once reported.
- `seer screenshot <out.png>` saves what the window shows.
- `seer quit` closes the viewer.

Every command takes `--json`, which prints the result as JSON on stdout; errors then also appear there as `{"error":{"code":"…","message":"…"}}`.

An agent that wants the user's opinion of two renders might open them as a group, wait for the user to mark what is wrong, and read the marks back:

```console
> seer --json open --group pr --caption before --caption after before.png after.png
{"type":"opened","images":[{"id":1,"path":"C:\\shots\\before.png","existing":false},{"id":2,"path":"C:\\shots\\after.png","existing":false}],"failed":[]}

> seer --json list
{"type":"list","images":[{"id":1,"path":"C:\\shots\\before.png","caption":"before","group":"pr","size":{"width":720,"height":480},"state":"loaded","missing":false},{"id":2,"path":"C:\\shots\\after.png","caption":"after","group":"pr","size":{"width":720,"height":480},"state":"loaded","missing":false}],"selected":1,"view":{"zoom":0.7375,"fit":true,"rotation":0,"visible":{"x":0.0,"y":0.0,"width":720.0,"height":480.0}},"compare":null}

> seer --json marks --wait
{"type":"marks","marks":[{"id":1,"image":1,"path":"C:\\shots\\before.png","rect":{"x":319,"y":338,"width":204,"height":83},"note":"raise the horizon here"}]}

> seer --json marks --wait --timeout 30
{"error":{"code":"timeout","message":"marking was not finished within 30 seconds"}}
```

Error codes are stable names, such as `no_viewer`, `file_not_found`, `no_images`, `unsupported_format`, `codec_missing`, `decode_failed`, `usage` and `timeout`; `src/error.rs` lists them all.

Exit codes:

- 0: success.
- 1: unexpected failure.
- 2: usage error.
- 3: no viewer is running (every command except `open`, `paste`, `install` and `uninstall`).
- 4: one or more files could not be opened; the others were. Also `paste` with no image on the clipboard.
- 5: `marks --wait` timed out.

`--instance <name>`, or the `SEER_INSTANCE` environment variable, picks which viewer `seer` and `seerw` use. Viewers on different instances are independent, which lets tests run without disturbing the viewer in use.

### The log

The viewer keeps a small log in `%LOCALAPPDATA%\Seer\logs\seerw.log`, of start-up times, images that could not be shown, graphics device trouble and panics. Nothing leaves the machine. The log holds no file names unless the `SEER_LOG_PATHS` environment variable is `1`.

## Developing Seer

Seer is a native Win32 program written in Rust. Building it needs the stable Rust toolchain and the Windows SDK's resource compiler, which comes with the Visual Studio C++ build tools; measuring test coverage also needs [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov).

Both executables are thin entry points over one library: `seer::cli` and `seer::viewer`. The viewer's behaviour lives in `src/model`, which has no window or graphics types, and in which only `model::set::DiskFiles`, the real side of the `Files` seam, reads the file system. `model::app::App` is a state machine that takes each input with the time it arrived, and returns the effects for the window to carry out and a plain-data scene for the renderer to draw. The `seer::viewer` module documentation describes how start-up reaches the first frame quickly.

- `cargo build` builds both programs, and `cargo run --bin seerw` or `cargo run --bin seer` runs one.
- `cargo test` runs the tests. The end-to-end tests drive headless viewers, so they never touch the desktop; [docs/developing.md](docs/developing.md) describes headless viewers and the debug commands.
- `cargo llvm-cov --all-targets --ignore-filename-regex 'src[\\/](bin[\\/]|testutil\.rs)' --fail-under-lines 75` runs the tests and fails if they cover less than 75% of lines, as CI does.
- `cargo fmt` formats the code, and `cargo clippy --all-targets -- -D warnings` lints it.
- `cargo build --release` then `cargo run --release --example bench` measures the cold start on a 12-megapixel JPEG. The target is a median under 150 ms from process creation to the first frame, on a mid-range desktop. With `-- --open` it measures opening an image into a running viewer, with a target under 100 ms. `--headless` leaves the window hidden.
- `cargo build` then `cargo run --example screenshots` makes this README's screenshots.

CI runs on pull requests, on pushes to `main` and on demand, on Windows. [docs/releasing.md](docs/releasing.md) describes how releases are made.

## Licence

Seer is released under the [MIT licence](LICENSE).
