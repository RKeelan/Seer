# Testing the viewer

Seer's end-to-end tests drive headless viewers through `seer.exe`, each on an instance of its own, so they never touch the desktop, the clipboard or a viewer already running. In Rust tests, `testutil::HeadlessViewer` sets one up. `AGENTS.md` describes how to drive one by hand.

## Headless viewers

`seerw --headless` runs the viewer without ever showing its window or taking the focus. It answers the command line like any viewer. It is always dark and draws in software, so its screenshots are the same on every machine.

- Clipboard: a headless viewer never touches it. Ctrl+C writes `clipboard.png` and `clipboard.dib` to the directory the `SEER_CLIPBOARD_DIR` environment variable names. Pasting reads that directory: the files listed one per line in `clipboard.files`, else `clipboard.png`, else the bitmap in `clipboard.dib`. Pasted folders are made in `pasted` inside it. Without the variable, copying and pasting fail.
- Saved images: a headless viewer saves the images it has open, and reopens them when started with none, only in the directory the `SEER_SESSION_DIR` environment variable names. The variable moves an ordinary viewer's saved images too.
- Log: a headless viewer logs only when `SEER_LOG_DIR` names a directory for the log. The variable moves an ordinary viewer's log too.

## Debug commands

These commands are hidden from `seer --help`:

- `seer debug input <event>…` feeds synthetic input to a headless viewer. Each argument is a JSON event or array of events, such as `{"type":"key","key":"right"}` or `{"type":"pointer_down","button":"right","at":{"x":120,"y":80}}`. A `note_text` event types a mark's note. An argument of `-` reads events from stdin, one JSON value per line. `model::app::Input` defines the events.
- `seer debug timings` reports the viewer's start-up timings in milliseconds from process creation. It also times the latest move to another image: `navigated` when the selection moved, `navigation_presented` when a frame showing the image was presented, and `navigation_decoded` when the decode that frame waited for finished, which is absent when the image had been decoded ahead.

`seerw --exit-after-first-frame` prints the start-up timings as JSON and exits once the first frame is presented. The cold-start benchmark, `examples/bench.rs`, uses it.
