//! The viewer's state machine: [`Input`] in, state change and [`Effect`]s out.
//!
//! The window procedure translates Win32 messages into [`Input`] and carries
//! out the [`Effect`]s; the pipe server's requests and the decoder's results
//! arrive as [`Input`] too. Nothing here touches Win32, so a whole session can
//! be driven in tests.
//!
//! The user-side inputs (keys, pointer, wheel, note text, window changes)
//! serialise as JSON objects tagged by `"type"`, which is how `seer debug
//! input` feeds synthetic input to a headless viewer:
//!
//! ```json
//! {"type":"key","key":"right"}
//! {"type":"key","key":"r","shift":true}
//! {"type":"pointer_down","button":"right","at":{"x":120,"y":80}}
//! {"type":"note_text","text":"this row has the wrong title bar"}
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::decode::cache::{self, Cache};
use crate::error::{Error, ErrorCode};
use crate::model::geometry::{PixelRect, PixelSize, Point, Rect, Rotation};
use crate::model::marks::{Marks, rect_between};
use crate::model::set::{Files, OpenSet, PathKey, normalise};
use crate::model::strip::{self, Layout, Strip};
use crate::model::view::{Frame, View, ZOOM_STEP};
use crate::model::{ImageId, MarkId};
use crate::protocol::{
    CompareLayout, ImageInfo, ImageRef, ListReply, LoadState, MarkInfo, OpenFailure, OpenFile,
    OpenReply, OpenedImage, Reply, Request, Response, ViewInfo,
};
use crate::render::scene::{Align, Colour, Interpolation, Item, Scene};
use crate::render::strip::{Palette, close_button, items as strip_items};

/// Identifies a pipe client's request while the viewer answers it, so the
/// reply reaches the right client. A `marks --wait` request keeps its id until
/// it is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub u64);

/// Something that happened, for the state machine to act on.
///
/// Positions are in client space: physical pixels from the client area's
/// top-left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Input {
    /// A key was pressed (or repeated while held).
    Key {
        /// The key.
        key: Key,
        /// The modifier keys held.
        #[serde(flatten)]
        modifiers: Modifiers,
    },
    /// A mouse button went down.
    PointerDown {
        /// The button.
        button: Button,
        /// Where.
        at: Point,
        /// The modifier keys held.
        #[serde(flatten)]
        modifiers: Modifiers,
    },
    /// The pointer moved.
    PointerMove {
        /// Where to.
        at: Point,
    },
    /// The pointer left the client area.
    PointerLeave,
    /// A mouse button came up.
    PointerUp {
        /// The button.
        button: Button,
        /// Where.
        at: Point,
    },
    /// A mouse button was double-clicked. Follows the second
    /// [`Input::PointerDown`].
    DoubleClick {
        /// The button.
        button: Button,
        /// Where.
        at: Point,
    },
    /// The mouse wheel turned or tilted, or a precision touchpad scrolled. A
    /// pinch on a touchpad arrives as a wheel with Ctrl held.
    Wheel {
        /// Where the pointer was.
        at: Point,
        /// How far, in notches. Turning the wheel away from the user, or
        /// tilting it right, is positive. Touchpads send fractions of a notch.
        delta: f64,
        /// Whether the wheel tilted, or a touchpad scrolled sideways, rather
        /// than turned.
        #[serde(default, skip_serializing_if = "is_false")]
        horizontal: bool,
        /// The modifier keys held.
        #[serde(flatten)]
        modifiers: Modifiers,
    },
    /// Zoom by `scale` about `at`. The window never sends this; `seer debug
    /// input` uses it to set an exact zoom.
    Pinch {
        /// The pinch's centre.
        at: Point,
        /// The factor the pinch scaled by since the previous [`Input::Pinch`].
        scale: f64,
    },
    /// The note field's text is now `text`. The window sends this as the user
    /// types; synthetic input uses it to type a note.
    NoteText {
        /// The field's whole text.
        text: String,
    },
    /// The client area's size changed.
    Resize {
        /// The new size, in physical pixels.
        size: PixelSize,
    },
    /// The window moved to a monitor with a different scale.
    Dpi {
        /// The new DPI; 96 is 100% scale.
        dpi: u32,
    },
    /// The system's light or dark setting changed.
    Theme {
        /// Whether apps should now be dark.
        dark: bool,
    },
    /// The user asked to close the window.
    CloseWindow,
    /// A wake-up requested by [`Effect::WakeAfter`] arrived.
    Tick,
    /// A pipe client sent a request. Answered by [`Effect::Reply`] with the
    /// same id.
    #[serde(skip)]
    Request {
        /// The request's id.
        id: RequestId,
        /// The request.
        request: Request,
    },
    /// The client that sent a request disconnected before it was answered.
    #[serde(skip)]
    Disconnected {
        /// The request's id.
        id: RequestId,
    },
    /// The decoder finished an image.
    #[serde(skip)]
    Decoded {
        /// The image.
        image: ImageId,
        /// What was decoded.
        target: DecodeTarget,
        /// The image's full size in pixels, after EXIF orientation.
        size: PixelSize,
    },
    /// The image last reported by [`Input::Decoded`] is an animation, and
    /// holds this many frames, each of the image's full size.
    #[serde(skip)]
    Animated {
        /// The image.
        image: ImageId,
        /// How many frames are held.
        frames: u32,
    },
    /// The decoder could not decode an image.
    #[serde(skip)]
    DecodeFailed {
        /// The image.
        image: ImageId,
        /// Why.
        error: Error,
    },
    /// An open image's file was written to.
    #[serde(skip)]
    FileChanged {
        /// The image.
        image: ImageId,
    },
    /// An open image's file was deleted or renamed away.
    #[serde(skip)]
    FileMissing {
        /// The image.
        image: ImageId,
    },
    /// The graphics device was lost, and every decoded image with it. Those
    /// the shown images and the selection's neighbours need are decoded
    /// again; the rest stay unloaded until they are needed.
    #[serde(skip)]
    DeviceLost,
    /// The window put what [`Effect::Copy`] asked for on the clipboard.
    #[serde(skip)]
    Copied {
        /// The size of what was copied, after rotation.
        size: PixelSize,
    },
    /// The window could not carry out [`Effect::Copy`].
    #[serde(skip)]
    CopyFailed,
    /// The window carried out [`Effect::Paste`]: these files, absolute,
    /// hold what was on the clipboard.
    #[serde(skip)]
    Pasted {
        /// The paste.
        paste: Paste,
        /// The files to open.
        files: Vec<PathBuf>,
        /// The files on the clipboard that could not be copied, and why.
        failed: Vec<OpenFailure>,
    },
    /// The window could not carry out [`Effect::Paste`].
    #[serde(skip)]
    PasteFailed {
        /// The paste.
        paste: Paste,
        /// Why; [`ErrorCode::NoImages`] when the clipboard holds no image.
        error: Error,
    },
}

/// A paste asked for with Ctrl+V or `seer paste`, which [`Effect::Paste`]
/// carries to the window and [`Input::Pasted`] brings back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paste {
    /// The request to answer, for `seer paste`.
    pub reply: Option<RequestId>,
    /// The group the images join.
    pub group: Option<String>,
    /// The caption each image gets.
    pub caption: Option<String>,
    /// Whether to bring the window to the foreground.
    pub activate: bool,
}

/// What the window must do on the state machine's behalf.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// What is shown has changed: rebuild the scene and present it.
    Redraw,
    /// Set the title bar's text.
    SetTitle {
        /// The text.
        title: String,
    },
    /// Answer a pipe client's request.
    Reply {
        /// The request's id.
        id: RequestId,
        /// The answer.
        response: Response,
    },
    /// Write the client area to a PNG and answer the request with
    /// [`crate::protocol::Reply::Screenshot`].
    Screenshot {
        /// The request's id.
        id: RequestId,
        /// Where to write the PNG.
        path: PathBuf,
    },
    /// Answer the request with the start-up timings, which the window keeps.
    ReportTimings {
        /// The request's id.
        id: RequestId,
    },
    /// Start decoding an image; the result arrives as [`Input::Decoded`] or
    /// [`Input::DecodeFailed`].
    Decode {
        /// The image.
        image: ImageId,
        /// The image's file.
        path: PathBuf,
        /// What to decode.
        target: DecodeTarget,
    },
    /// Decode an image ahead of need, once nothing asked for by
    /// [`Effect::Decode`] is waiting. The result arrives as for `Decode`.
    Prefetch {
        /// The image.
        image: ImageId,
        /// The image's file.
        path: PathBuf,
        /// What to decode.
        target: DecodeTarget,
    },
    /// Drop the queued decodes of an image. One already running still
    /// reports its result.
    CancelDecode {
        /// The image.
        image: ImageId,
    },
    /// Drop an image's decoded bitmap, to stay within the memory budget or
    /// because the image was closed.
    Evict {
        /// The image.
        image: ImageId,
    },
    /// Show the note field over the client area, or move it there if shown,
    /// holding `text`. The scene draws the field's box at `rect`; the window
    /// puts its text control inside it, [`NOTE_PADDING`] from each side.
    ShowNoteField {
        /// Where, in client space.
        rect: Rect,
        /// The field's text.
        text: String,
    },
    /// Hide the note field.
    HideNoteField,
    /// Set the pointer's shape over the client area.
    SetCursor {
        /// The shape.
        cursor: Cursor,
    },
    /// Bring the window to the foreground.
    Activate,
    /// Flash the taskbar button, without taking focus.
    FlashTaskbar,
    /// Start watching an image's file for changes.
    Watch {
        /// The image.
        image: ImageId,
        /// Its file.
        path: PathBuf,
    },
    /// Stop watching an image's file.
    Unwatch {
        /// The image.
        image: ImageId,
    },
    /// Send [`Input::Tick`] after a delay, for the readout's fade and timeouts.
    /// A later request replaces an earlier one still pending.
    WakeAfter {
        /// The delay in milliseconds.
        ms: u64,
    },
    /// Put part of an image's full-resolution pixels on the clipboard,
    /// turned as the view turns it, and report the result as
    /// [`Input::Copied`] or [`Input::CopyFailed`]. Sent only once the image
    /// is decoded in full.
    Copy {
        /// The image.
        image: ImageId,
        /// The image's full size, which `region` is within. A bitmap held at
        /// another size, such as a large SVG document's rasterisation, is
        /// scaled to it.
        size: PixelSize,
        /// The part to copy, in the image's own pixels.
        region: PixelRect,
        /// The view's rotation, applied to the copy.
        rotation: Rotation,
    },
    /// Read the clipboard and save a copy of the files or the image on it in
    /// the pasted folder. Report the copies as [`Input::Pasted`], or the
    /// failure as [`Input::PasteFailed`].
    Paste {
        /// The paste.
        paste: Paste,
    },
    /// Delete a pasted file whose image has been closed. The file is the
    /// viewer's own copy of what was pasted.
    Discard {
        /// The file.
        path: PathBuf,
    },
    /// Close the window and end the process.
    Quit,
}

/// What to decode for an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodeTarget {
    /// A version large enough to show the whole image fitted within this
    /// size without enlarging it, keeping the aspect ratio. It needs no
    /// knowledge of the image's shape, so it suits the first decode of an
    /// image at window size.
    Fit {
        /// The area the image is fitted within.
        within: PixelSize,
    },
    /// The full-resolution image.
    Full,
    /// A thumbnail for the strip, no larger than this in either dimension.
    Thumbnail {
        /// The largest acceptable size.
        at_most: PixelSize,
    },
}

/// A pointer shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cursor {
    /// The normal arrow.
    Arrow,
    /// Crosshairs, for drawing a mark.
    Crosshair,
    /// A pointing hand, over something clickable.
    Hand,
    /// Four arrows, while panning.
    Move,
    /// A left-right arrow, over the split view's divider.
    SizeWestEast,
}

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    /// The primary button.
    Left,
    /// The secondary button.
    Right,
    /// The wheel button.
    Middle,
}

/// The modifier keys held during an input. Serialised as optional `ctrl`,
/// `shift`, `alt` and `space` booleans, present only when true.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Modifiers {
    /// Ctrl.
    #[serde(skip_serializing_if = "is_false")]
    pub ctrl: bool,
    /// Shift.
    #[serde(skip_serializing_if = "is_false")]
    pub shift: bool,
    /// Alt.
    #[serde(skip_serializing_if = "is_false")]
    pub alt: bool,
    /// The space bar, which makes a drag pan whichever button it uses.
    #[serde(skip_serializing_if = "is_false")]
    pub space: bool,
}

impl Modifiers {
    /// No modifiers.
    pub const NONE: Modifiers = Modifiers {
        ctrl: false,
        shift: false,
        alt: false,
        space: false,
    };
    /// Ctrl alone.
    pub const CTRL: Modifiers = Modifiers {
        ctrl: true,
        shift: false,
        alt: false,
        space: false,
    };
    /// Shift alone.
    pub const SHIFT: Modifiers = Modifiers {
        ctrl: false,
        shift: true,
        alt: false,
        space: false,
    };
}

/// A key on the keyboard, independent of layout where it matters.
///
/// Serialised as a lower-case name (`"left"`, `"page_up"`, `"f2"`) or, for
/// [`Key::Char`], the character itself (`"r"`, `"0"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Key {
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Delete.
    Delete,
    /// Backspace.
    Backspace,
    /// Escape.
    Escape,
    /// Enter, on the main keyboard or the keypad.
    Enter,
    /// Tab.
    Tab,
    /// The space bar.
    Space,
    /// The plus key, on the main keyboard (the key shared with `=`) or the
    /// keypad.
    Plus,
    /// The minus key, on the main keyboard or the keypad.
    Minus,
    /// A function key, F1 to F24.
    Function(u8),
    /// A letter, digit or punctuation key, as the lower-case character it
    /// types without Shift: R with or without Shift is `Char('r')`. The one
    /// exception is `Char('?')`, which is the character typed, whichever key
    /// types it, since `?` is on a different key in each keyboard layout.
    Char(char),
}

const NAMED_KEYS: [(Key, &str); 16] = [
    (Key::Left, "left"),
    (Key::Right, "right"),
    (Key::Up, "up"),
    (Key::Down, "down"),
    (Key::Home, "home"),
    (Key::End, "end"),
    (Key::PageUp, "page_up"),
    (Key::PageDown, "page_down"),
    (Key::Delete, "delete"),
    (Key::Backspace, "backspace"),
    (Key::Escape, "escape"),
    (Key::Enter, "enter"),
    (Key::Tab, "tab"),
    (Key::Space, "space"),
    (Key::Plus, "plus"),
    (Key::Minus, "minus"),
];

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Function(n) => write!(f, "f{n}"),
            Key::Char(c) => write!(f, "{c}"),
            key => {
                let (_, name) = NAMED_KEYS
                    .iter()
                    .find(|(named, _)| named == key)
                    .expect("every other key is named");
                f.write_str(name)
            }
        }
    }
}

impl FromStr for Key {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let lower = name.to_lowercase();
        let mut chars = lower.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            return Ok(Key::Char(c));
        }
        if let Some((key, _)) = NAMED_KEYS.iter().find(|(_, named)| *named == lower) {
            return Ok(*key);
        }
        if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
            && (1..=24).contains(&n)
        {
            return Ok(Key::Function(n));
        }
        Err(format!("unknown key \"{name}\""))
    }
}

impl From<Key> for String {
    fn from(key: Key) -> Self {
        key.to_string()
    }
}

impl TryFrom<String> for Key {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        name.parse()
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// The title bar's text, ahead of the usual title, while an agent waits on
/// `marks --wait`. The banner across the top of the client area says the same.
pub const WAITING_TITLE: &str = "Agent waiting for your marks (Ctrl+Enter when done)";

/// What the note field shows while it is empty.
pub const NOTE_PROMPT: &str = "Add a note (Enter to save, Esc to cancel)";

/// The space between the note field's box and its text, in pixels at 100%
/// scale.
pub const NOTE_PADDING: f64 = 6.0;

/// The note field's fill and text colours, in the dark theme or the light.
/// The scene draws the field's box in them, and the window gives its text
/// control the same, so the two look like one field.
pub const fn note_colours(dark: bool) -> (Colour, Colour) {
    let colours = theme_colours(dark);
    (colours.field, colours.text)
}

/// The colours that follow the light or dark theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThemeColours {
    /// Behind the images.
    pub background: Colour,
    /// Text, on any of the fills.
    pub text: Colour,
    /// The title bar and the thumbnail strip.
    pub panel: Colour,
    /// The note field.
    pub field: Colour,
    /// The title while the window is in the background.
    pub faint: Colour,
    /// The line around the window.
    pub line: Colour,
    /// The outline of the selected image and of the note field.
    pub accent: Colour,
}

/// The light theme: cream paper and dark brown ink, with a deep green
/// accent.
const LIGHT: ThemeColours = ThemeColours {
    background: Colour::rgb(0xF2, 0xEB, 0xDC),
    text: Colour::rgb(0x2A, 0x20, 0x1B),
    panel: Colour::rgb(0xF9, 0xF5, 0xEC),
    field: Colour::rgb(0xE9, 0xE0, 0xCC),
    faint: Colour::rgb(0x7A, 0x6D, 0x61),
    line: Colour::rgb(0xDC, 0xD0, 0xBB),
    accent: Colour::rgb(0x1F, 0x5C, 0x3F),
};

/// The dark theme: warm black paper and cream ink, with a pale green accent.
const DARK: ThemeColours = ThemeColours {
    background: Colour::rgb(0x1A, 0x17, 0x14),
    text: Colour::rgb(0xE4, 0xDA, 0xC6),
    panel: Colour::rgb(0x22, 0x1C, 0x19),
    field: Colour::rgb(0x26, 0x20, 0x1C),
    faint: Colour::rgb(0x8E, 0x82, 0x73),
    line: Colour::rgb(0x3A, 0x30, 0x2B),
    accent: Colour::rgb(0x8F, 0xC4, 0xA3),
};

/// The dark theme's colours or the light's.
pub const fn theme_colours(dark: bool) -> ThemeColours {
    if dark { DARK } else { LIGHT }
}

/// The colours of the window's frame: its title bar, the title's text, and
/// the line around the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameColours {
    /// The title bar's fill.
    pub caption: Colour,
    /// The title's text.
    pub text: Colour,
    /// The line around the window.
    pub border: Colour,
}

/// The window frame's colours in the dark theme or the light, while the
/// window is active or in the background. The title bar takes the theme's
/// panel colour, as the strip does, rather than the system's accent colour,
/// and the title fades while the window is in the background.
pub const fn frame_colours(dark: bool, active: bool) -> FrameColours {
    let colours = theme_colours(dark);
    FrameColours {
        caption: colours.panel,
        text: if active { colours.text } else { colours.faint },
        border: colours.line,
    }
}

/// The heading of the list of shortcuts that `?` and F1 show.
pub const SHORTCUTS_TITLE: &str = "Keyboard shortcuts";

/// The list of shortcuts that `?` and F1 show: the keys, and what they do.
pub const SHORTCUTS: [(&str, &str); 19] = [
    ("← → ↑ ↓, Page Up, Page Down", "Previous or next image"),
    ("Home, End", "First or last image"),
    ("Ctrl+Wheel, pinch, Ctrl++, Ctrl+−", "Zoom"),
    ("Ctrl+B", "Zoom to window"),
    ("Ctrl+0", "Actual size"),
    ("Wheel, Shift+Wheel", "Scroll up and down, left and right"),
    ("Drag, Space+drag, Space+arrow keys", "Pan"),
    ("R, Shift+R", "Rotate clockwise, anticlockwise"),
    (
        "Delete, Ctrl+W",
        "Close the image, or delete the selected mark",
    ),
    ("Ctrl+C", "Copy the image, or the selected mark's area"),
    ("Ctrl+V", "Paste"),
    ("Right-drag, M", "Draw a mark, or toggle mark mode"),
    ("F2", "Edit the selected mark's note"),
    ("Ctrl+Enter", "Finish marking"),
    ("Shift+click, Ctrl+click", "Select thumbnails"),
    ("G", "Group the selected images"),
    ("C", "Compare the image's group"),
    ("S", "Switch between compare and split view"),
    ("?, F1", "Show or hide this list"),
];

/// How long the zoom readout takes to fade in.
const READOUT_FADE_IN: Duration = Duration::from_millis(150);
/// How long after the last zoom change the readout starts to fade out.
const READOUT_HOLD: Duration = Duration::from_millis(1000);
/// How long the readout takes to fade out.
const READOUT_FADE_OUT: Duration = Duration::from_millis(300);
/// What the readout says when a copy could not be made.
pub const COPY_FAILED: &str = "Copy failed";
/// What the readout says when `C` is pressed on an image in no group.
pub const NOT_IN_A_GROUP: &str = "Not in a group: select thumbnails and press G";
/// What the readout says when Ctrl+V finds no image on the clipboard.
pub const NOTHING_TO_PASTE: &str = "No image to paste";
/// What the readout says when a paste could not be made.
pub const PASTE_FAILED: &str = "Paste failed";
/// The interval between frames of the readout's fade.
const FRAME: Duration = Duration::from_millis(16);
/// How far, in pixels at 100% scale, the pointer must move with a button
/// down before a press becomes a drag.
const DRAG_THRESHOLD: f64 = 4.0;
/// The zoom from which pixels are drawn as squares so they can be inspected.
const NEAREST_FROM: f64 = 4.0;
/// How far, in pixels at 100% scale, one notch of the wheel scrolls the
/// image.
const WHEEL_SCROLL: f64 = 100.0;
/// How far, in pixels at 100% scale, Space with an arrow key scrolls the
/// image.
const KEY_SCROLL: f64 = 20.0;

/// The fill of the banner shown while an agent waits for marks, and the
/// Done button's text: a deep green, the same in both themes.
const CLOTH: Colour = Colour::rgb(0x1E, 0x4D, 0x36);
/// The banner's text and the Done button's fill: cream, on [`CLOTH`].
const ON_CLOTH: Colour = Colour::rgb(0xED, 0xE4, 0xCF);
const WHITE: Colour = Colour::rgb(255, 255, 255);
const BLACK: Colour = Colour::rgb(0, 0, 0);
const MARK: Colour = Colour::rgb(255, 0, 0);
/// Blue: told apart from the marks' red even by red-green colour-blind users,
/// and about as visible as red against both light and dark content.
const SELECTED_MARK: Colour = Colour::rgb(0, 120, 255);

/// How the viewer starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// Whether the viewer was started with `--headless`, which allows
    /// [`Request::DebugInput`].
    pub headless: bool,
    /// The client area's size.
    pub size: PixelSize,
    /// The window's DPI; 96 is 100% scale.
    pub dpi: u32,
    /// Whether apps are dark.
    pub dark: bool,
}

/// The viewer's state: the open set, the views, the marks, and what the user
/// is in the middle of doing.
///
/// [`App::handle`] takes each [`Input`] with the time it arrived, changes the
/// state, and returns the [`Effect`]s for the window to carry out.
/// [`App::scene`] describes what the window should show. `App` has no clock of
/// its own: the time passed to `handle` drives the zoom readout's fade and the
/// timeouts of `marks --wait`, and `App` asks for an [`Input::Tick`] with
/// [`Effect::WakeAfter`] when it next needs to look at the time.
pub struct App {
    files: Box<dyn Files>,
    headless: bool,
    size: PixelSize,
    dpi: u32,
    dark: bool,
    now: Instant,
    set: OpenSet,
    images: HashMap<ImageId, ImageState>,
    marks: Marks,
    compare: Option<Compare>,
    mark_mode: bool,
    /// Whether the list of shortcuts is shown.
    shortcuts: bool,
    /// The thumbnails picked in the strip with Shift or Ctrl, for `G` to
    /// put in a new group.
    picked: Vec<ImageId>,
    selected_mark: Option<MarkId>,
    note: Option<Note>,
    gesture: Gesture,
    pointer: Option<Point>,
    waiters: Vec<Waiter>,
    zoom_changed: Option<Instant>,
    /// The image Ctrl+B last fitted, and its view before then, for a second
    /// Ctrl+B to return to.
    before_fit: Option<(ImageId, View)>,
    /// What the readout shows in place of the zoom, such as the result of a
    /// copy, and since when.
    notice: Option<(String, Instant)>,
    /// A copy asked for and not yet sent, waiting for its image's full
    /// decode.
    copy: Option<CopyAsk>,
    /// The images opened from pasted files, which are deleted once closed.
    pasted: HashSet<ImageId>,
    strip: Strip,
    shown: Shown,
    cache: Cache,
}

/// What the model knows about an image beyond its place in the set.
struct ImageState {
    size: Option<PixelSize>,
    state: LoadState,
    error: Option<Error>,
    missing: bool,
    full_requested: bool,
    /// The priority of the decode asked for by [`App::schedule`] and not yet
    /// returned, if there is one.
    pending: Option<Priority>,
    view: View,
    /// The image's full size, once its thumbnail is decoded.
    thumbnail: Option<PixelSize>,
    thumbnail_requested: bool,
}

impl ImageState {
    fn new() -> Self {
        ImageState {
            size: None,
            state: LoadState::Loading,
            error: None,
            missing: false,
            full_requested: false,
            pending: None,
            view: View::default(),
            thumbnail: None,
            thumbnail_requested: false,
        }
    }
}

/// Why an image is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Priority {
    /// It is on screen: [`Effect::Decode`].
    Shown,
    /// It is next to the selection: [`Effect::Prefetch`].
    Ahead,
}

/// Compare view: a group's images shown together with one shared view.
struct Compare {
    group: String,
    layout: CompareLayout,
    view: View,
    /// The split layout's divider, as a fraction of the width.
    split: f64,
}

/// The note field, open on a mark being made or on an existing mark.
struct Note {
    target: NoteTarget,
    text: String,
}

enum NoteTarget {
    New { image: ImageId, rect: PixelRect },
    Existing(MarkId),
}

/// What a held mouse button is doing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gesture {
    Idle,
    /// Panning, once the pointer has moved far enough to count as a drag;
    /// a click until then.
    Pan {
        button: Button,
        image: ImageId,
        start: Point,
        last: Point,
        moved: bool,
    },
    /// Drawing a mark.
    Draw {
        button: Button,
        image: ImageId,
        start: Point,
        current: Point,
    },
    /// Moving the split layout's divider.
    Divider {
        button: Button,
    },
    /// Scrolling the thumbnail strip by dragging it, once the pointer has
    /// moved far enough to count as a drag; until then, a click on `image`'s
    /// thumbnail, if the press was on one.
    Strip {
        image: Option<ImageId>,
        start: Point,
        last: Point,
        moved: bool,
    },
}

impl Gesture {
    fn button(&self) -> Option<Button> {
        match *self {
            Gesture::Idle => None,
            Gesture::Pan { button, .. }
            | Gesture::Draw { button, .. }
            | Gesture::Divider { button } => Some(button),
            Gesture::Strip { .. } => Some(Button::Left),
        }
    }

    fn image(&self) -> Option<ImageId> {
        match *self {
            Gesture::Pan { image, .. } | Gesture::Draw { image, .. } => Some(image),
            Gesture::Idle | Gesture::Divider { .. } | Gesture::Strip { .. } => None,
        }
    }
}

/// A copy asked for with Ctrl+C: the image, and the part of it a selected
/// mark covers, or `None` for all of it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CopyAsk {
    image: ImageId,
    region: Option<PixelRect>,
}

/// A `marks --wait` request not yet answered.
struct Waiter {
    id: RequestId,
    deadline: Option<Instant>,
    timeout_ms: u64,
    clear: bool,
}

/// What the window has been told, so effects are sent only on a change.
struct Shown {
    title: Option<String>,
    cursor: Cursor,
    /// Where the note field is and what it holds.
    note_field: Option<(Rect, String)>,
    wake_at: Option<Instant>,
}

/// Where an image is drawn.
#[derive(Clone, Debug, PartialEq)]
struct Pane {
    image: ImageId,
    /// The area the image is placed in.
    viewport: Rect,
    /// The part of the viewport the image may cover.
    clip: Rect,
    /// Where its caption goes, if it shows one.
    label: Option<(Rect, Align)>,
}

impl App {
    /// A viewer with nothing open, recognising files through `files`.
    pub fn new(config: Config, files: Box<dyn Files>, now: Instant) -> Self {
        App {
            files,
            headless: config.headless,
            size: config.size,
            dpi: config.dpi,
            dark: config.dark,
            now,
            set: OpenSet::new(),
            images: HashMap::new(),
            marks: Marks::new(),
            compare: None,
            mark_mode: false,
            shortcuts: false,
            picked: Vec::new(),
            selected_mark: None,
            note: None,
            gesture: Gesture::Idle,
            pointer: None,
            waiters: Vec::new(),
            zoom_changed: None,
            before_fit: None,
            notice: None,
            copy: None,
            pasted: HashSet::new(),
            strip: Strip::default(),
            shown: Shown {
                title: None,
                cursor: Cursor::Arrow,
                note_field: None,
                wake_at: None,
            },
            cache: Cache::new(cache::MAX_BUDGET),
        }
    }

    /// Sets the most memory, in bytes, that decoded images may take.
    /// [`cache::budget`] gives the usual figure for the machine.
    pub fn set_cache_budget(&mut self, bytes: u64) {
        self.cache.set_budget(bytes);
    }

    /// Acts on an input that arrived at `now`, and returns what the window
    /// must do. `now` must come from a monotonic clock; an earlier time than
    /// the last is treated as the last.
    pub fn handle(&mut self, input: Input, now: Instant) -> Vec<Effect> {
        let before = self.scene();
        self.now = self.now.max(now);
        let mut effects = Vec::new();
        self.expire_waiters(&mut effects);
        self.apply(input, &mut effects);
        self.settle(&before, &mut effects);
        effects
    }

    /// The open set.
    pub fn set(&self) -> &OpenSet {
        &self.set
    }

    /// The marks.
    #[cfg(test)]
    pub fn marks(&self) -> &Marks {
        &self.marks
    }

    /// Whether a plain left drag draws a mark rather than panning.
    #[cfg(test)]
    pub fn mark_mode(&self) -> bool {
        self.mark_mode
    }

    /// Whether any client is waiting on `marks --wait`.
    pub fn waiting(&self) -> bool {
        !self.waiters.is_empty()
    }

    /// Whether the viewer is in the dark theme.
    pub fn dark(&self) -> bool {
        self.dark
    }

    fn apply(&mut self, input: Input, effects: &mut Vec<Effect>) {
        match input {
            Input::Key { key, modifiers } => self.key(key, modifiers, effects),
            Input::PointerDown {
                button,
                at,
                modifiers,
            } => self.pointer_down(button, at, modifiers, effects),
            Input::PointerMove { at } => self.pointer_move(at),
            Input::PointerLeave => self.pointer = None,
            Input::PointerUp { button, at } => self.pointer_up(button, at),
            Input::DoubleClick { button, at } => self.double_click(button, at),
            Input::Wheel {
                at,
                delta,
                horizontal,
                modifiers,
            } => self.wheel(at, delta, horizontal, modifiers),
            Input::Pinch { at, scale } => self.zoom_at(at, scale),
            Input::NoteText { text } => {
                if let Some(note) = &mut self.note {
                    note.text = text;
                }
            }
            Input::Resize { size } => self.size = size,
            Input::Dpi { dpi } => self.dpi = dpi,
            Input::Theme { dark } => self.dark = dark,
            Input::CloseWindow => self.quit(effects),
            Input::Tick => self.shown.wake_at = None,
            Input::Request { id, request } => self.request(id, request, effects),
            Input::Disconnected { id } => self.waiters.retain(|waiter| waiter.id != id),
            Input::Decoded {
                image,
                target,
                size,
            } => self.decoded(image, target, size),
            Input::Animated { image, frames } => {
                if let Some(size) = self.images.get(&image).and_then(|state| state.size) {
                    let frame = cache::bitmap_bytes(size, DecodeTarget::Full);
                    self.cache.hold(image, frame * u64::from(frames));
                }
            }
            Input::DecodeFailed { image, error } => {
                if let Some(state) = self.images.get_mut(&image) {
                    state.state = LoadState::Failed;
                    state.error = Some(error);
                    state.pending = None;
                }
            }
            Input::FileChanged { image } => {
                if let Some(state) = self.images.get_mut(&image) {
                    // Decodes of the old file no longer count. Any old pixels
                    // stand in, as a preview does, until `schedule` asks for
                    // the file again, which it does only once the image is
                    // on screen or next to the selection.
                    state.missing = false;
                    state.thumbnail_requested = false;
                    if state.pending.take().is_some() {
                        effects.push(Effect::CancelDecode { image });
                    }
                    state.full_requested = false;
                    state.error = None;
                    state.state = match state.state {
                        LoadState::Loaded | LoadState::Preview => LoadState::Preview,
                        LoadState::Loading | LoadState::Failed => LoadState::Loading,
                    };
                }
            }
            Input::FileMissing { image } => {
                if let Some(state) = self.images.get_mut(&image) {
                    state.missing = true;
                }
            }
            Input::DeviceLost => self.device_lost(),
            Input::Copied { size } => {
                self.notify(format!("Copied {} × {}", size.width, size.height));
            }
            Input::CopyFailed => self.notify(COPY_FAILED.to_string()),
            Input::Pasted {
                paste,
                files,
                failed,
            } => self.pasted(paste, files, failed, effects),
            Input::PasteFailed { paste, error } => {
                self.notify(
                    if error.code == ErrorCode::NoImages {
                        NOTHING_TO_PASTE
                    } else {
                        PASTE_FAILED
                    }
                    .to_string(),
                );
                if let Some(id) = paste.reply {
                    effects.push(Effect::Reply {
                        id,
                        response: Response::Error(error),
                    });
                }
            }
        }
    }

    /// Opens the files a paste produced, as `seer open` would, and answers
    /// `seer paste` with what was opened.
    fn pasted(
        &mut self,
        paste: Paste,
        files: Vec<PathBuf>,
        failed: Vec<OpenFailure>,
        effects: &mut Vec<Effect>,
    ) {
        let files = files
            .into_iter()
            .map(|path| OpenFile {
                path,
                caption: paste.caption.clone(),
            })
            .collect();
        let mut reply = self.open(files, paste.group, false, paste.activate, None, effects);
        if let Reply::Opened(opened) = &mut reply {
            self.pasted.extend(
                opened
                    .images
                    .iter()
                    .filter(|image| !image.existing)
                    .map(|image| image.id),
            );
            opened.failed.splice(0..0, failed);
            if opened.images.is_empty() {
                self.notify(PASTE_FAILED.to_string());
            }
        }
        if let Some(id) = paste.reply {
            effects.push(Effect::Reply {
                id,
                response: Response::Ok(reply),
            });
        }
    }

    /// Forgets every decoded image and thumbnail, as if evicted. A decode
    /// still under way is left to finish, since its pixels are not on the
    /// device.
    fn device_lost(&mut self) {
        for (image, state) in &mut self.images {
            if matches!(state.state, LoadState::Preview | LoadState::Loaded) {
                state.state = LoadState::Loading;
                if state.pending.is_none() {
                    state.full_requested = false;
                }
                self.cache.forget(*image);
            }
            // The strip asks again for the thumbnails it shows.
            if state.thumbnail.is_some() {
                state.thumbnail_requested = false;
            }
        }
    }

    // Keys.

    fn key(&mut self, key: Key, modifiers: Modifiers, effects: &mut Vec<Effect>) {
        if self.note.is_some() {
            // The note field has the focus; only Enter and Escape reach here.
            match key {
                Key::Enter => {
                    self.commit_note();
                    if modifiers.ctrl {
                        self.finish_marking(effects);
                    }
                }
                Key::Escape => self.note = None,
                _ => {}
            }
            return;
        }
        if modifiers.alt {
            return;
        }
        if matches!(key, Key::Char('?') | Key::Function(1)) && !modifiers.ctrl {
            self.shortcuts = !self.shortcuts;
            return;
        }
        // Any other key hides the list of shortcuts, and Escape does only
        // that; the others then do their usual job.
        if std::mem::take(&mut self.shortcuts) && key == Key::Escape {
            return;
        }
        if modifiers.space && matches!(key, Key::Left | Key::Right | Key::Up | Key::Down) {
            self.pan_key(key, modifiers.ctrl);
            return;
        }
        if modifiers.ctrl {
            match key {
                Key::Enter => self.finish_marking(effects),
                Key::Char('w') => self.close_selected(effects),
                Key::Char('c') => self.ask_copy(),
                Key::Char('v') => effects.push(Effect::Paste {
                    paste: Paste {
                        reply: None,
                        group: None,
                        caption: None,
                        activate: true,
                    },
                }),
                Key::Plus | Key::Minus | Key::Char('0') => self.zoom_key(key),
                Key::Char('b') => self.toggle_fit(),
                _ => {}
            }
            return;
        }
        match key {
            Key::Left | Key::Up | Key::PageUp => self.navigate(|set| {
                set.step(-1);
            }),
            Key::Right | Key::Down | Key::PageDown => self.navigate(|set| {
                set.step(1);
            }),
            Key::Home => self.navigate(OpenSet::select_first),
            Key::End => self.navigate(OpenSet::select_last),
            Key::Delete => match self.selected_mark.take() {
                Some(mark) => {
                    self.marks.remove(mark);
                }
                None => self.close_selected(effects),
            },
            Key::Escape => self.escape(),
            Key::Char('r') => {
                if let Some(image) = self.set.selected() {
                    let view = self.view_mut(image);
                    if modifiers.shift {
                        view.rotate_anticlockwise();
                    } else {
                        view.rotate_clockwise();
                    }
                }
            }
            Key::Char('m') => {
                self.mark_mode = !self.mark_mode;
                if let Gesture::Draw { .. } = self.gesture {
                    self.gesture = Gesture::Idle;
                }
            }
            Key::Char('c') => self.toggle_compare(),
            Key::Char('g') => self.group_picked(),
            Key::Char('s') => {
                if let Some(compare) = &mut self.compare {
                    compare.layout = match compare.layout {
                        CompareLayout::Tiles => CompareLayout::Split,
                        CompareLayout::Split => CompareLayout::Tiles,
                    };
                }
            }
            Key::Function(2) => {
                if let Some(mark) = self.selected_mark {
                    self.edit_mark(mark);
                }
            }
            _ => {}
        }
    }

    fn navigate(&mut self, step: impl FnOnce(&mut OpenSet)) {
        let before = self.set.selected();
        step(&mut self.set);
        if self.set.selected() != before {
            self.selected_mark = None;
        }
    }

    fn escape(&mut self) {
        if let Gesture::Draw { .. } = self.gesture {
            self.gesture = Gesture::Idle;
        } else if !self.picked.is_empty() {
            self.picked.clear();
        } else if self.mark_mode {
            self.mark_mode = false;
        } else {
            self.selected_mark = None;
        }
    }

    /// Ctrl with `+` or `-` zooms in or out, and Ctrl+0 shows the image at
    /// 100%.
    fn zoom_key(&mut self, key: Key) {
        self.change_zoom(None, |view, frame, at| match key {
            Key::Plus => view.zoom_about(frame, at, ZOOM_STEP),
            Key::Minus => view.zoom_about(frame, at, 1.0 / ZOOM_STEP),
            _ => view.zoom_to(frame, at, 1.0),
        });
    }

    /// Ctrl+B fits the selected image to the window, or if it is already
    /// fitted, returns it to the zoom and position it had before Ctrl+B
    /// fitted it.
    fn toggle_fit(&mut self) {
        let Some(image) = self.set.selected() else {
            return;
        };
        let before = self
            .before_fit
            .take()
            .filter(|(fitted, _)| *fitted == image)
            .map(|(_, view)| view);
        let fitted = self.view(image).is_fit();
        if !fitted {
            self.before_fit = Some((image, *self.view(image)));
        }
        self.change_zoom(None, |view, _, _| match (fitted, before) {
            (false, _) => view.fit(),
            (true, Some(before)) => view.restore_zoom(&before),
            (true, None) => {}
        });
    }

    /// Space with an arrow key scrolls the selected image that way, and with
    /// Ctrl too, ten times as far.
    fn pan_key(&mut self, key: Key, far: bool) {
        let Some((pane, frame)) = self
            .selected_pane()
            .and_then(|pane| self.frame(&pane).map(|frame| (pane, frame)))
        else {
            return;
        };
        let distance = KEY_SCROLL * self.scale() * if far { 10.0 } else { 1.0 };
        // Scrolling right moves the image left.
        let delta = match key {
            Key::Left => Point::new(distance, 0.0),
            Key::Right => Point::new(-distance, 0.0),
            Key::Up => Point::new(0.0, distance),
            _ => Point::new(0.0, -distance),
        };
        self.view_mut(pane.image).pan(frame, delta);
    }

    /// The wheel scrolls the strip when over it. Elsewhere it scrolls the
    /// image under the pointer: up and down, or with Shift or when tilted,
    /// left and right. With Ctrl it zooms about the pointer.
    fn wheel(&mut self, at: Point, delta: f64, horizontal: bool, modifiers: Modifiers) {
        if let Some(arranged) = self.arranged_strip()
            && arranged.bounds.contains(at)
        {
            let step = strip::THUMBNAIL_WIDTH * self.scale();
            let delta = if horizontal { delta } else { -delta };
            self.strip.scroll_by(delta * step, &arranged);
            return;
        }
        if modifiers.ctrl {
            self.zoom_at(at, ZOOM_STEP.powf(delta));
            return;
        }
        let Some((pane, frame)) = self
            .pane_at(at)
            .and_then(|pane| self.frame(&pane).map(|frame| (pane, frame)))
        else {
            return;
        };
        // Turning the wheel away scrolls up, which moves the image down, and
        // with Shift scrolls left; tilting it right scrolls right.
        let distance = delta * WHEEL_SCROLL * self.scale();
        let delta = if horizontal {
            Point::new(-distance, 0.0)
        } else if modifiers.shift {
            Point::new(distance, 0.0)
        } else {
            Point::new(0.0, distance)
        };
        self.view_mut(pane.image).pan(frame, delta);
    }

    fn zoom_at(&mut self, at: Point, factor: f64) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        self.change_zoom(Some(at), |view, frame, at| {
            view.zoom_about(frame, at, factor)
        });
    }

    /// Changes the view of the pane under `at`, or of the selected image about
    /// its middle, and shows the zoom readout if the zoom changed.
    fn change_zoom(&mut self, at: Option<Point>, change: impl FnOnce(&mut View, Frame, Point)) {
        let pane = match at {
            Some(at) => self.pane_at(at),
            None => self.selected_pane(),
        };
        let Some((pane, frame)) = pane.and_then(|pane| self.frame(&pane).map(|f| (pane, f))) else {
            return;
        };
        let at = at.unwrap_or_else(|| pane.viewport.centre());
        let before = self.view(pane.image).zoom(frame);
        change(self.view_mut(pane.image), frame, at);
        if self.view(pane.image).zoom(frame) != before {
            self.zoom_changed = Some(self.now);
            self.notice = None;
        }
    }

    /// Asks to copy the selected mark's part of its image, or with no mark
    /// selected the whole selected image. [`App::send_copy`] sends it once
    /// the image is decoded in full.
    fn ask_copy(&mut self) {
        let mark = self.selected_mark.and_then(|mark| self.marks.get(mark));
        self.copy = match mark {
            Some(mark) => Some(CopyAsk {
                image: mark.image,
                region: Some(mark.rect),
            }),
            None => self.set.selected().map(|image| CopyAsk {
                image,
                region: None,
            }),
        };
    }

    /// Sends the copy asked for once its image is decoded in full, and
    /// forgets it if the image fails to decode or is no longer shown.
    fn send_copy(&mut self, shown: &[ImageId], effects: &mut Vec<Effect>) {
        let Some(ask) = self.copy else {
            return;
        };
        let Some(state) = self.images.get(&ask.image) else {
            self.copy = None;
            return;
        };
        if !shown.contains(&ask.image) || state.state == LoadState::Failed {
            self.copy = None;
            return;
        }
        let (LoadState::Loaded, Some(size)) = (state.state, state.size) else {
            return;
        };
        self.copy = None;
        // A mark made before the file changed may lie partly outside it now.
        let region = ask.region.unwrap_or(PixelRect::whole(size)).within(size);
        match region {
            Some(region) => effects.push(Effect::Copy {
                image: ask.image,
                size,
                region,
                rotation: self.view(ask.image).rotation(),
            }),
            None => self.notify(COPY_FAILED.to_string()),
        }
    }

    /// Shows `text` in the readout, in place of the zoom.
    fn notify(&mut self, text: String) {
        self.notice = Some((text, self.now));
        self.zoom_changed = None;
    }

    fn toggle_compare(&mut self) {
        match self.compare.take() {
            Some(compare) => {
                if let Some(image) = self.set.selected() {
                    *self.view_mut(image) = compare.view;
                }
            }
            None => {
                self.start_compare();
                if self.compare.is_none() && self.set.selected().is_some() {
                    self.notify(NOT_IN_A_GROUP.to_string());
                }
            }
        }
    }

    /// A click on a thumbnail in the strip. Shift picks the thumbnails from
    /// the shown image's to this one, and Ctrl picks this one or drops it,
    /// both leaving the shown image as it is; a plain click shows the image
    /// and drops the picks.
    fn click_thumbnail(&mut self, image: ImageId, modifiers: Modifiers) {
        if modifiers.shift {
            let order: Vec<ImageId> = self.set.iter().map(|entry| entry.id).collect();
            let index = |id| order.iter().position(|&other| other == id);
            let (Some(to), Some(from)) = (index(image), self.set.selected().and_then(index)) else {
                return;
            };
            self.picked = order[from.min(to)..=from.max(to)].to_vec();
        } else if modifiers.ctrl {
            match self.picked.iter().position(|&id| id == image) {
                Some(index) => {
                    self.picked.remove(index);
                }
                None => self.picked.push(image),
            }
        } else {
            self.picked.clear();
            self.navigate(|set| {
                set.select(image);
            });
        }
    }

    /// Puts the picked images, or the shown one if none are picked, into a
    /// new group.
    fn group_picked(&mut self) {
        let ids = match self.picked.is_empty() {
            true => self.set.selected().into_iter().collect(),
            false => std::mem::take(&mut self.picked),
        };
        self.set.make_group(&ids);
    }

    fn start_compare(&mut self) {
        let Some(entry) = self.set.selected_entry() else {
            return;
        };
        let Some(group) = entry.group.clone() else {
            return;
        };
        self.compare = Some(Compare {
            group,
            layout: CompareLayout::Tiles,
            view: self.images[&entry.id].view,
            split: 0.5,
        });
    }

    // The pointer.

    fn pointer_down(
        &mut self,
        button: Button,
        at: Point,
        modifiers: Modifiers,
        effects: &mut Vec<Effect>,
    ) {
        self.pointer = Some(at);
        if self.gesture != Gesture::Idle {
            return;
        }
        // A click while the list of shortcuts shows only hides it.
        if std::mem::take(&mut self.shortcuts) {
            return;
        }
        self.commit_note();
        if button == Button::Left {
            if self.done_button().is_some_and(|done| done.contains(at)) {
                self.finish_marking(effects);
                return;
            }
            if self.banner().is_some_and(|banner| banner.contains(at)) {
                return;
            }
            if let Some(layout) = self
                .strip_layout()
                .filter(|layout| layout.bounds.contains(at))
            {
                let image = layout.image_at(at);
                let picking = modifiers.shift || modifiers.ctrl;
                match image {
                    Some(image) if picking => self.click_thumbnail(image, modifiers),
                    Some(image) if self.close_button().is_some_and(|(_, hot)| hot) => {
                        self.remove(image, effects);
                    }
                    _ => {
                        self.gesture = Gesture::Strip {
                            image,
                            start: at,
                            last: at,
                            moved: false,
                        };
                    }
                }
                return;
            }
            if self.near_divider(at) {
                self.gesture = Gesture::Divider { button };
                return;
            }
        }
        if let Some(mark) = self.note_at(at) {
            self.selected_mark = Some(mark);
            return;
        }
        let Some(pane) = self.pane_at(at) else {
            return;
        };
        let draw = !modifiers.space
            && (button == Button::Right || (button == Button::Left && self.mark_mode));
        if !draw {
            self.gesture = Gesture::Pan {
                button,
                image: pane.image,
                start: at,
                last: at,
                moved: false,
            };
        } else if self.frame(&pane).is_some() {
            self.gesture = Gesture::Draw {
                button,
                image: pane.image,
                start: at,
                current: at,
            };
        }
    }

    fn pointer_move(&mut self, at: Point) {
        self.pointer = Some(at);
        match self.gesture {
            Gesture::Idle => {}
            Gesture::Pan {
                button,
                image,
                start,
                last,
                moved,
            } => {
                let moved = moved || distance(start, at) >= self.drag_threshold();
                if moved
                    && let Some(frame) = self.pane_for(image).and_then(|pane| self.frame(&pane))
                {
                    let delta = Point::new(at.x - last.x, at.y - last.y);
                    self.view_mut(image).pan(frame, delta);
                }
                self.gesture = Gesture::Pan {
                    button,
                    image,
                    start,
                    last: if moved { at } else { last },
                    moved,
                };
            }
            Gesture::Draw {
                button,
                image,
                start,
                ..
            } => {
                self.gesture = Gesture::Draw {
                    button,
                    image,
                    start,
                    current: at,
                };
            }
            Gesture::Strip {
                image,
                start,
                last,
                moved,
            } => {
                let moved = moved || distance(start, at) >= self.drag_threshold();
                if moved && let Some(arranged) = self.arranged_strip() {
                    self.strip.scroll_by(last.x - at.x, &arranged);
                }
                self.gesture = Gesture::Strip {
                    image,
                    start,
                    last: if moved { at } else { last },
                    moved,
                };
            }
            Gesture::Divider { .. } => {
                let area = self.area();
                if let Some(compare) = &mut self.compare
                    && area.width > 0.0
                {
                    compare.split = ((at.x - area.x) / area.width).clamp(0.05, 0.95);
                }
            }
        }
    }

    fn pointer_up(&mut self, button: Button, at: Point) {
        self.pointer = Some(at);
        let gesture = self.gesture;
        if gesture.button() != Some(button) {
            return;
        }
        self.gesture = Gesture::Idle;
        match gesture {
            Gesture::Pan {
                image,
                moved: false,
                ..
            } => self.click(image, at),
            Gesture::Strip {
                image: Some(image),
                moved: false,
                ..
            } => self.click_thumbnail(image, Modifiers::default()),
            Gesture::Draw { image, start, .. } => {
                if distance(start, at) < self.drag_threshold() {
                    self.click(image, at);
                    return;
                }
                let Some(frame) = self.pane_for(image).and_then(|pane| self.frame(&pane)) else {
                    return;
                };
                let view = self.view(image);
                let rect = rect_between(
                    view.to_image(frame, start),
                    view.to_image(frame, at),
                    frame.image,
                );
                if let Some(rect) = rect {
                    self.selected_mark = None;
                    self.note = Some(Note {
                        target: NoteTarget::New { image, rect },
                        text: String::new(),
                    });
                }
            }
            _ => {}
        }
    }

    fn double_click(&mut self, button: Button, at: Point) {
        if button != Button::Left {
            return;
        }
        let mark = self.note_at(at).or_else(|| {
            self.pane_at(at)
                .and_then(|pane| self.mark_at(pane.image, at))
        });
        if let Some(mark) = mark {
            self.gesture = Gesture::Idle;
            self.edit_mark(mark);
        }
    }

    /// A click selects the mark under it, and in the tiles layout the tile's
    /// image too.
    fn click(&mut self, image: ImageId, at: Point) {
        if self
            .compare
            .as_ref()
            .is_some_and(|compare| compare.layout == CompareLayout::Tiles)
        {
            self.set.select(image);
        }
        self.selected_mark = self.mark_at(image, at);
    }

    fn mark_at(&self, image: ImageId, at: Point) -> Option<MarkId> {
        let frame = self.pane_for(image).and_then(|pane| self.frame(&pane))?;
        let view = self.view(image);
        let tolerance = self.drag_threshold() / view.zoom(frame);
        self.marks.hit(image, view.to_image(frame, at), tolerance)
    }

    /// The mark whose drawn note is at `at`, topmost first: notes are drawn
    /// over the images, so they can be hit outside their own pane.
    fn note_at(&self, at: Point) -> Option<MarkId> {
        let scale = self.scale();
        self.panes().iter().rev().find_map(|pane| {
            let frame = self.frame(pane)?;
            let view = self.view(pane.image);
            let marks: Vec<_> = self.marks.for_image(pane.image).collect();
            marks.into_iter().rev().find_map(|mark| {
                let whole = view.rect_to_client(frame, mark.rect.into());
                let visible = intersect(whole, pane.clip)?;
                (!mark.note.is_empty() && note_label(visible, scale).contains(at))
                    .then_some(mark.id)
            })
        })
    }

    fn drag_threshold(&self) -> f64 {
        DRAG_THRESHOLD * self.scale()
    }

    // Marking.

    fn edit_mark(&mut self, mark: MarkId) {
        if let Some(existing) = self.marks.get(mark) {
            self.selected_mark = Some(mark);
            self.note = Some(Note {
                target: NoteTarget::Existing(mark),
                text: existing.note.clone(),
            });
        }
    }

    fn commit_note(&mut self) {
        match self.note.take() {
            Some(Note {
                target: NoteTarget::New { image, rect },
                text,
            }) => {
                self.marks.add(image, rect, text);
            }
            Some(Note {
                target: NoteTarget::Existing(mark),
                text,
            }) => {
                self.marks.set_note(mark, text);
            }
            None => {}
        }
    }

    /// Answers every `marks --wait` with the marks, and clears them if any
    /// waiter asked to.
    fn finish_marking(&mut self, effects: &mut Vec<Effect>) {
        self.commit_note();
        if self.waiters.is_empty() {
            return;
        }
        let reply = Response::Ok(Reply::Marks {
            marks: self.mark_infos(),
        });
        let mut clear = false;
        for waiter in self.waiters.drain(..) {
            clear |= waiter.clear;
            effects.push(Effect::Reply {
                id: waiter.id,
                response: reply.clone(),
            });
        }
        if clear {
            self.marks.clear();
        }
    }

    fn expire_waiters(&mut self, effects: &mut Vec<Effect>) {
        let now = self.now;
        self.waiters.retain(|waiter| {
            let expired = waiter.deadline.is_some_and(|deadline| deadline <= now);
            if expired {
                effects.push(Effect::Reply {
                    id: waiter.id,
                    response: Response::Error(Error::new(
                        ErrorCode::Timeout,
                        format!(
                            "marking was not finished within {} seconds",
                            waiter.timeout_ms as f64 / 1000.0
                        ),
                    )),
                });
            }
            !expired
        });
    }

    /// The marks, in the order of their images in the set and, within an
    /// image, the order they were made.
    fn mark_infos(&self) -> Vec<MarkInfo> {
        self.set
            .iter()
            .flat_map(|entry| {
                self.marks.for_image(entry.id).map(|mark| MarkInfo {
                    id: mark.id,
                    image: mark.image,
                    path: entry.path.clone(),
                    rect: mark.rect,
                    note: mark.note.clone(),
                })
            })
            .collect()
    }

    fn quit(&mut self, effects: &mut Vec<Effect>) {
        self.finish_marking(effects);
        effects.push(Effect::Quit);
    }

    // Requests from pipe clients.

    fn request(&mut self, id: RequestId, request: Request, effects: &mut Vec<Effect>) {
        let reply = match request {
            Request::Open {
                files,
                group,
                compare,
                activate,
                select,
            } => Ok(self.open(files, group, compare, activate, select, effects)),
            Request::Paste {
                group,
                caption,
                activate,
            } => {
                effects.push(Effect::Paste {
                    paste: Paste {
                        reply: Some(id),
                        group,
                        caption,
                        activate,
                    },
                });
                return;
            }
            Request::List => Ok(Reply::List(self.list())),
            Request::Close { images } => {
                let mut ids = Vec::new();
                let mut not_found = Vec::new();
                for image in images {
                    match self.resolve(&image) {
                        Some(found) if !ids.contains(&found) => ids.push(found),
                        Some(_) => {}
                        None => not_found.push(image),
                    }
                }
                Ok(self.close(ids, not_found, effects))
            }
            Request::CloseAll => {
                let ids = self.set.iter().map(|entry| entry.id).collect();
                Ok(self.close(ids, Vec::new(), effects))
            }
            Request::Clear { group } => {
                let ids = self.set.group(&group);
                Ok(self.close(ids, Vec::new(), effects))
            }
            Request::Marks {
                wait,
                timeout_ms,
                clear,
            } => {
                if wait {
                    self.waiters.push(Waiter {
                        id,
                        deadline: timeout_ms.map(|ms| self.now + Duration::from_millis(ms)),
                        timeout_ms: timeout_ms.unwrap_or_default(),
                        clear,
                    });
                    return;
                }
                let marks = self.mark_infos();
                if clear {
                    self.marks.clear();
                }
                Ok(Reply::Marks { marks })
            }
            Request::Screenshot { path } => {
                effects.push(Effect::Screenshot { id, path });
                return;
            }
            Request::Quit => {
                effects.push(Effect::Reply {
                    id,
                    response: Response::Ok(Reply::Done),
                });
                self.quit(effects);
                return;
            }
            Request::DebugInput { events } => {
                if self.headless {
                    for event in events {
                        self.apply(event, effects);
                        self.tidy(effects);
                    }
                    Ok(Reply::Done)
                } else {
                    Err(Error::new(
                        ErrorCode::NotHeadless,
                        "debug input needs a viewer started with --headless",
                    ))
                }
            }
            Request::DebugTimings => {
                effects.push(Effect::ReportTimings { id });
                return;
            }
        };
        effects.push(Effect::Reply {
            id,
            response: reply.into(),
        });
    }

    fn open(
        &mut self,
        files: Vec<OpenFile>,
        group: Option<String>,
        compare: bool,
        activate: bool,
        select: Option<usize>,
        effects: &mut Vec<Effect>,
    ) -> Reply {
        let mut images = Vec::new();
        let mut failed = Vec::new();
        let mut chosen = None;
        let none_given = files.is_empty();
        let files = self.expand_folders(files, &mut failed);
        for (index, file) in files {
            let canonical = match self.files.canonical(&file.path) {
                Ok(canonical) => canonical,
                Err(error) => {
                    failed.push(OpenFailure {
                        path: file.path,
                        error,
                    });
                    continue;
                }
            };
            let (id, existing) = self.set.add(
                file.path.clone(),
                PathKey::new(&canonical),
                file.caption,
                group.clone(),
            );
            // The image is decoded when it is shown or next to the selection;
            // see `schedule`.
            let retry = existing && self.images[&id].state == LoadState::Failed;
            // A file whose codec is missing is still decoded when its turn
            // comes, so the window shows why it failed, but is reported now.
            if (!existing || retry)
                && let Some(error) = self.files.missing_codec(&file.path)
            {
                failed.push(OpenFailure {
                    path: file.path.clone(),
                    error,
                });
            }
            if retry {
                let old = self.images.get_mut(&id).expect("in the set");
                old.state = LoadState::Loading;
                old.error = None;
                old.full_requested = false;
                old.pending = None;
            } else if !existing {
                self.images.insert(id, ImageState::new());
                effects.push(Effect::Watch {
                    image: id,
                    path: file.path.clone(),
                });
            }
            if select == Some(index) && chosen.is_none() {
                chosen = Some(id);
            }
            images.push(OpenedImage {
                id,
                path: file.path,
                existing,
            });
        }
        if let Some(shown) = chosen.or(images.first().map(|image| image.id)) {
            self.navigate(|set| {
                set.select(shown);
            });
            if compare
                && group.is_some()
                && self.compare.as_ref().map(|compare| &compare.group) != group.as_ref()
            {
                self.start_compare();
            }
            effects.push(if activate {
                Effect::Activate
            } else {
                Effect::FlashTaskbar
            });
        } else if none_given && activate {
            // Opening nothing only brings the window forward, as a second
            // viewer started with no files asks.
            effects.push(Effect::Activate);
        }
        Reply::Opened(OpenReply { images, failed })
    }

    /// Replaces each folder among the files to open with the images directly
    /// in it, each paired with the index of the file it came from. A folder
    /// that cannot be listed, has no images, or was given a caption, which
    /// would not say which image it belongs to, goes in `failed`.
    fn expand_folders(
        &self,
        files: Vec<OpenFile>,
        failed: &mut Vec<OpenFailure>,
    ) -> Vec<(usize, OpenFile)> {
        let mut expanded = Vec::with_capacity(files.len());
        for (index, file) in files.into_iter().enumerate() {
            let listed = match self.files.folder_images(&file.path) {
                None => {
                    expanded.push((index, file));
                    continue;
                }
                Some(_) if file.caption.is_some() => Err(Error::folder_caption(&file.path)),
                Some(Ok(images)) if images.is_empty() => Err(Error::new(
                    ErrorCode::NoImages,
                    format!("{} has no images Seer reads", file.path.display()),
                )),
                Some(listed) => listed,
            };
            match listed {
                Ok(images) => expanded.extend(images.into_iter().map(|path| {
                    (
                        index,
                        OpenFile {
                            path,
                            caption: None,
                        },
                    )
                })),
                Err(error) => failed.push(OpenFailure {
                    path: file.path,
                    error,
                }),
            }
        }
        expanded
    }

    fn list(&self) -> ListReply {
        let images = self
            .set
            .iter()
            .map(|entry| {
                let state = &self.images[&entry.id];
                ImageInfo {
                    id: entry.id,
                    path: entry.path.clone(),
                    caption: entry.caption.clone(),
                    group: entry.group.clone(),
                    size: state.size,
                    state: state.state,
                    error: state.error.clone(),
                    missing: state.missing,
                }
            })
            .collect();
        let view = self.selected_pane().and_then(|pane| {
            let frame = self.frame(&pane)?;
            let view = self.view(pane.image);
            Some(ViewInfo {
                zoom: view.zoom(frame),
                fit: view.is_fit(),
                rotation: view.rotation(),
                visible: view.visible(frame),
            })
        });
        ListReply {
            images,
            selected: self.set.selected(),
            view,
            compare: self.compare.as_ref().map(|compare| compare.layout),
        }
    }

    fn resolve(&self, image: &ImageRef) -> Option<ImageId> {
        match image {
            ImageRef::Id(id) => self.set.get(*id).map(|entry| entry.id),
            ImageRef::Path(path) => {
                // A file deleted since it was opened can still be closed by
                // the path it was opened with.
                let canonical = self
                    .files
                    .canonical(path)
                    .unwrap_or_else(|_| normalise(path));
                self.set.find(&PathKey::new(&canonical))
            }
        }
    }

    fn close(
        &mut self,
        ids: Vec<ImageId>,
        not_found: Vec<ImageRef>,
        effects: &mut Vec<Effect>,
    ) -> Reply {
        for &id in &ids {
            self.remove(id, effects);
        }
        Reply::Closed {
            closed: ids,
            not_found,
        }
    }

    fn close_selected(&mut self, effects: &mut Vec<Effect>) {
        if let Some(id) = self.set.selected() {
            self.remove(id, effects);
        }
    }

    fn remove(&mut self, id: ImageId, effects: &mut Vec<Effect>) {
        if let Some(entry) = self.set.remove(id) {
            self.images.remove(&id);
            self.marks.remove_image(id);
            self.cache.forget(id);
            effects.push(Effect::CancelDecode { image: id });
            effects.push(Effect::Evict { image: id });
            effects.push(Effect::Unwatch { image: id });
            if self.pasted.remove(&id) {
                effects.push(Effect::Discard { path: entry.path });
            }
        }
    }

    fn decoded(&mut self, image: ImageId, target: DecodeTarget, size: PixelSize) {
        let Some(state) = self.images.get_mut(&image) else {
            return;
        };
        if let DecodeTarget::Thumbnail { .. } = target {
            state.thumbnail = Some(size);
            return;
        }
        state.size = Some(size);
        state.error = None;
        match target {
            DecodeTarget::Full => {
                state.state = LoadState::Loaded;
                state.pending = None;
                self.cache.hold(image, cache::bitmap_bytes(size, target));
            }
            DecodeTarget::Fit { .. } => {
                if state.state != LoadState::Loaded {
                    if state.state != LoadState::Preview {
                        state.pending = None;
                    }
                    state.state = LoadState::Preview;
                    self.cache.hold(image, cache::bitmap_bytes(size, target));
                }
            }
            // Taken above.
            DecodeTarget::Thumbnail { .. } => {}
        }
    }

    // Keeping the state consistent and telling the window what changed.

    /// Drops state that refers to something no longer shown, asks for the
    /// full decode of each shown image that has only a preview, scrolls the
    /// strip to a newly selected image, and asks for the thumbnails the strip
    /// shows.
    fn tidy(&mut self, effects: &mut Vec<Effect>) {
        self.picked.retain(|&id| self.set.get(id).is_some());
        if let Some(compare) = &self.compare {
            let group = self.set.selected_entry().and_then(|e| e.group.as_ref());
            if group != Some(&compare.group) {
                self.compare = None;
            }
        }
        let panes = self.panes();
        let shown = |image: ImageId| panes.iter().any(|pane| pane.image == image);
        let note_image = self.note.as_ref().and_then(|note| match note.target {
            NoteTarget::New { image, .. } => Some(image),
            NoteTarget::Existing(mark) => self.marks.get(mark).map(|mark| mark.image),
        });
        if !note_image.is_some_and(shown) {
            self.note = None;
        }
        let mark_image = self
            .selected_mark
            .and_then(|mark| self.marks.get(mark))
            .map(|mark| mark.image);
        if !mark_image.is_some_and(shown) {
            self.selected_mark = None;
        }
        if self.gesture.image().is_some_and(|image| !shown(image)) {
            self.gesture = Gesture::Idle;
        }
        if let Gesture::Divider { .. } = self.gesture
            && !self.split_shown()
        {
            self.gesture = Gesture::Idle;
        }
        if self
            .zoom_changed
            .is_some_and(|changed| self.now - changed >= READOUT_HOLD + READOUT_FADE_OUT)
        {
            self.zoom_changed = None;
        }
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, shown)| self.now - *shown >= READOUT_HOLD + READOUT_FADE_OUT)
        {
            self.notice = None;
        }
        let shown: Vec<ImageId> = panes.iter().map(|pane| pane.image).collect();
        self.send_copy(&shown, effects);
        self.schedule(&shown, effects);
        self.schedule_strip(effects);
    }

    /// Asks for the decodes the images on screen and next to the selection
    /// need, cancels those no longer needed, and evicts what the memory
    /// budget cannot hold.
    ///
    /// An image on screen is decoded at window size first, then in full. Its
    /// neighbours in the set are decoded the same way, ahead of need, at a
    /// lower priority.
    fn schedule(&mut self, shown: &[ImageId], effects: &mut Vec<Effect>) {
        let order: Vec<ImageId> = self.set.iter().map(|entry| entry.id).collect();
        let ahead: Vec<ImageId> = self
            .set
            .selected()
            .map(|selected| cache::neighbours(&order, selected))
            .unwrap_or_default()
            .into_iter()
            .filter(|image| !shown.contains(image))
            .collect();
        for image in &order {
            let state = self.images.get_mut(image).expect("in the set");
            if state.pending.is_some() && !shown.contains(image) && !ahead.contains(image) {
                state.pending = None;
                state.full_requested = false;
                effects.push(Effect::CancelDecode { image: *image });
            }
        }
        let wanted = shown
            .iter()
            .map(|&image| (image, Priority::Shown))
            .chain(ahead.iter().map(|&image| (image, Priority::Ahead)));
        for (image, priority) in wanted {
            self.ask_decode(image, priority, effects);
        }
        self.cache.show(shown);
        let keep: Vec<ImageId> = shown.iter().chain(&ahead).copied().collect();
        for image in self.cache.evict(&keep) {
            let state = self.images.get_mut(&image).expect("in the set");
            state.state = LoadState::Loading;
            state.full_requested = false;
            state.pending = None;
            effects.push(Effect::Evict { image });
        }
    }

    /// Asks for the next decode `image` needs, at `priority`. A decode asked
    /// for ahead of need is asked for again at once if the image is now on
    /// screen.
    fn ask_decode(&mut self, image: ImageId, priority: Priority, effects: &mut Vec<Effect>) {
        let empty = self.size.width == 0 || self.size.height == 0;
        let state = self.images.get_mut(&image).expect("in the set");
        let target = match state.state {
            LoadState::Loading if empty => DecodeTarget::Full,
            LoadState::Loading => DecodeTarget::Fit { within: self.size },
            LoadState::Preview => DecodeTarget::Full,
            LoadState::Loaded | LoadState::Failed => return,
        };
        let asked = match state.state {
            LoadState::Loading => state.pending.is_some(),
            _ => state.full_requested,
        };
        if asked {
            if !(state.pending == Some(Priority::Ahead) && priority == Priority::Shown) {
                return;
            }
            effects.push(Effect::CancelDecode { image });
        }
        state.pending = Some(priority);
        if target == DecodeTarget::Full {
            state.full_requested = true;
        }
        let path = self.set.get(image).expect("in the set").path.clone();
        effects.push(match priority {
            Priority::Shown => Effect::Decode {
                image,
                path,
                target,
            },
            Priority::Ahead => Effect::Prefetch {
                image,
                path,
                target,
            },
        });
    }

    /// Scrolls the strip to a newly selected image, and asks for the
    /// thumbnails it shows that have not been asked for.
    fn schedule_strip(&mut self, effects: &mut Vec<Effect>) {
        let Some(arranged) = self.arranged_strip() else {
            return;
        };
        self.strip.reveal(self.set.selected(), &arranged);
        let layout = self.strip.place(arranged);
        let at_most = layout.thumbnail_size();
        for cell in layout.visible() {
            let state = self.images.get_mut(&cell.image).expect("in the set");
            if !state.thumbnail_requested {
                state.thumbnail_requested = true;
                effects.push(Effect::Decode {
                    image: cell.image,
                    path: self.set.get(cell.image).expect("in the set").path.clone(),
                    target: DecodeTarget::Thumbnail { at_most },
                });
            }
        }
    }

    fn settle(&mut self, before: &Scene, effects: &mut Vec<Effect>) {
        self.tidy(effects);
        if self.scene() != *before {
            effects.push(Effect::Redraw);
        }

        let title = self.title();
        if self.shown.title.as_ref() != Some(&title) {
            self.shown.title = Some(title.clone());
            effects.push(Effect::SetTitle { title });
        }

        let cursor = self.cursor();
        if self.shown.cursor != cursor {
            self.shown.cursor = cursor;
            effects.push(Effect::SetCursor { cursor });
        }

        let field = self
            .note_field()
            .zip(self.note.as_ref().map(|note| note.text.clone()));
        if field != self.shown.note_field {
            match &field {
                Some((rect, text)) => effects.push(Effect::ShowNoteField {
                    rect: *rect,
                    text: text.clone(),
                }),
                None => effects.push(Effect::HideNoteField),
            }
            self.shown.note_field = field;
        }

        if let Some(wake) = self.next_wake()
            && self.shown.wake_at.is_none_or(|pending| wake < pending)
        {
            self.shown.wake_at = Some(wake);
            let nanos = wake.saturating_duration_since(self.now).as_nanos();
            effects.push(Effect::WakeAfter {
                ms: u64::try_from(nanos.div_ceil(1_000_000)).unwrap_or(u64::MAX),
            });
        }
    }

    fn next_wake(&self) -> Option<Instant> {
        let readout = self.readout_since().map(|changed| {
            let age = self.now - changed;
            if age < READOUT_FADE_IN || age >= READOUT_HOLD {
                self.now + FRAME
            } else {
                changed + READOUT_HOLD
            }
        });
        let waiters = self.waiters.iter().filter_map(|waiter| waiter.deadline);
        readout.into_iter().chain(waiters).min()
    }

    /// The window title: the image's name, size and caption, or the group in
    /// compare view, after the waiting notice while an agent waits.
    pub fn title(&self) -> String {
        let mut parts = Vec::new();
        if let Some(compare) = &self.compare {
            parts.push(compare.group.clone());
            parts.push("compare".to_string());
        } else if let Some(entry) = self.set.selected_entry() {
            parts.push(file_name(&entry.path));
            if let Some(size) = self.images[&entry.id].size {
                parts.push(format!("{} × {}", size.width, size.height));
            }
            if let Some(caption) = &entry.caption {
                parts.push(caption.clone());
            }
        }
        parts.push("Seer".to_string());
        if self.waiting() {
            parts.insert(0, WAITING_TITLE.to_string());
        }
        parts.join(" — ")
    }

    fn cursor(&self) -> Cursor {
        match self.gesture {
            Gesture::Pan { moved: true, .. } | Gesture::Strip { moved: true, .. } => {
                return Cursor::Move;
            }
            Gesture::Divider { .. } => return Cursor::SizeWestEast,
            Gesture::Draw { .. } => return Cursor::Crosshair,
            _ => {}
        }
        if let Some(at) = self.pointer {
            if self.done_button().is_some_and(|done| done.contains(at)) {
                return Cursor::Hand;
            }
            if self.close_button().is_some_and(|(_, hot)| hot) {
                return Cursor::Hand;
            }
            if self.near_divider(at) {
                return Cursor::SizeWestEast;
            }
        }
        if self.mark_mode {
            Cursor::Crosshair
        } else {
            Cursor::Arrow
        }
    }

    /// Where the note field goes: beside its mark, inside the client area.
    fn note_field(&self) -> Option<Rect> {
        let note = self.note.as_ref()?;
        let (image, rect) = match note.target {
            NoteTarget::New { image, rect } => (image, rect),
            NoteTarget::Existing(mark) => {
                let mark = self.marks.get(mark)?;
                (mark.image, mark.rect)
            }
        };
        let frame = self.pane_for(image).and_then(|pane| self.frame(&pane))?;
        let mark = self.view(image).rect_to_client(frame, rect.into());
        let scale = self.scale();
        let (width, height, gap) = (240.0 * scale, 28.0 * scale, 8.0 * scale);
        let client = self.area();
        let mut x = mark.right() + gap;
        if x + width > client.right() {
            x = mark.x - gap - width;
        }
        let x = x.clamp(0.0, (client.width - width).max(0.0));
        let y = mark.y.clamp(0.0, (client.height - height).max(0.0));
        Some(Rect::new(x, y, width, height))
    }

    // Layout.

    fn scale(&self) -> f64 {
        if self.dpi == 0 {
            1.0
        } else {
            f64::from(self.dpi) / 96.0
        }
    }

    /// The client area above the strip, where images are shown.
    fn area(&self) -> Rect {
        let strip = if self.strip_shown() {
            strip::bounds(self.size, self.scale()).height
        } else {
            0.0
        };
        Rect::new(
            0.0,
            0.0,
            f64::from(self.size.width),
            f64::from(self.size.height) - strip,
        )
    }

    /// The strip shows when there is more than one image to choose from.
    fn strip_shown(&self) -> bool {
        self.set.len() > 1
    }

    /// The strip's layout, unscrolled, if it is shown.
    fn arranged_strip(&self) -> Option<Layout> {
        self.strip_shown().then(|| {
            strip::arrange(
                self.set
                    .iter()
                    .map(|entry| (entry.id, entry.group.as_deref())),
                strip::bounds(self.size, self.scale()),
                self.scale(),
            )
        })
    }

    /// The strip's layout as shown, if it is.
    fn strip_layout(&self) -> Option<Layout> {
        self.arranged_strip()
            .map(|arranged| self.strip.place(arranged))
    }

    /// The close button of the thumbnail under the pointer, and whether the
    /// pointer is on the button or just outside it. There is none during a
    /// drag or while the list of shortcuts shows.
    fn close_button(&self) -> Option<(Rect, bool)> {
        if self.gesture != Gesture::Idle || self.shortcuts {
            return None;
        }
        let at = self.pointer?;
        let layout = self.strip_layout()?;
        let image = layout.image_at(at)?;
        let button = layout.close_button(image)?;
        let reach = strip::CLOSE_REACH * self.scale();
        let target = Rect::new(
            button.x - reach,
            button.y - reach,
            button.width + 2.0 * reach,
            button.height + 2.0 * reach,
        );
        Some((button, target.contains(at)))
    }

    fn panes(&self) -> Vec<Pane> {
        let area = self.area();
        let Some(selected) = self.set.selected() else {
            return Vec::new();
        };
        let Some(compare) = &self.compare else {
            return vec![Pane {
                image: selected,
                viewport: area,
                clip: area,
                label: None,
            }];
        };
        let members = self.set.group(&compare.group);
        let scale = self.scale();
        match compare.layout {
            CompareLayout::Tiles => {
                let count = members.len();
                let columns = if count <= 3 {
                    count
                } else {
                    count.isqrt() + usize::from(count.isqrt().pow(2) < count)
                };
                let rows = count.div_ceil(columns);
                let width = area.width / columns as f64;
                let height = area.height / rows as f64;
                let (gap, caption) = (4.0 * scale, 28.0 * scale);
                members
                    .iter()
                    .enumerate()
                    .map(|(index, &image)| {
                        let x = area.x + (index % columns) as f64 * width;
                        let y = area.y + (index / columns) as f64 * height;
                        let inner = (width - 2.0 * gap).max(0.0);
                        let viewport = Rect::new(
                            x + gap,
                            y + gap,
                            inner,
                            (height - 2.0 * gap - caption).max(0.0),
                        );
                        let label = Rect::new(x + gap, viewport.bottom(), inner, caption);
                        Pane {
                            image,
                            viewport,
                            clip: viewport,
                            label: Some((label, Align::Centre)),
                        }
                    })
                    .collect()
            }
            CompareLayout::Split => {
                let index = members.iter().position(|&id| id == selected).unwrap_or(0);
                let other = members[(index + 1) % members.len()];
                let divider = self.divider_x(compare);
                let left = Rect::new(area.x, area.y, divider - area.x, area.height);
                let right = Rect::new(divider, area.y, area.right() - divider, area.height);
                let inset = 8.0 * scale;
                let label = |side: Rect| {
                    Rect::new(
                        side.x + inset,
                        side.y + inset,
                        (side.width - 2.0 * inset).max(0.0),
                        24.0 * scale,
                    )
                };
                vec![
                    Pane {
                        image: selected,
                        viewport: area,
                        clip: left,
                        label: Some((label(left), Align::Start)),
                    },
                    Pane {
                        image: other,
                        viewport: area,
                        clip: right,
                        label: Some((label(right), Align::End)),
                    },
                ]
            }
        }
    }

    fn divider_x(&self, compare: &Compare) -> f64 {
        let area = self.area();
        area.x + area.width * compare.split
    }

    fn split_shown(&self) -> bool {
        self.compare
            .as_ref()
            .is_some_and(|compare| compare.layout == CompareLayout::Split)
    }

    fn near_divider(&self, at: Point) -> bool {
        match &self.compare {
            Some(compare) if compare.layout == CompareLayout::Split => {
                (at.x - self.divider_x(compare)).abs() <= 6.0 * self.scale()
                    && self.area().contains(at)
            }
            _ => false,
        }
    }

    fn pane_at(&self, at: Point) -> Option<Pane> {
        self.panes().into_iter().find(|pane| pane.clip.contains(at))
    }

    fn pane_for(&self, image: ImageId) -> Option<Pane> {
        self.panes().into_iter().find(|pane| pane.image == image)
    }

    fn selected_pane(&self) -> Option<Pane> {
        self.set.selected().and_then(|image| self.pane_for(image))
    }

    fn frame(&self, pane: &Pane) -> Option<Frame> {
        let size = self.images[&pane.image].size?;
        Some(Frame::new(size, pane.viewport))
    }

    /// The view an image is shown with: compare view's shared view, or its
    /// own.
    fn view(&self, image: ImageId) -> &View {
        match &self.compare {
            Some(compare) => &compare.view,
            None => &self.images[&image].view,
        }
    }

    fn view_mut(&mut self, image: ImageId) -> &mut View {
        match &mut self.compare {
            Some(compare) => &mut compare.view,
            None => &mut self.images.get_mut(&image).expect("in the set").view,
        }
    }

    fn banner(&self) -> Option<Rect> {
        self.waiting()
            .then(|| Rect::new(0.0, 0.0, f64::from(self.size.width), 40.0 * self.scale()))
    }

    fn done_button(&self) -> Option<Rect> {
        let banner = self.banner()?;
        let scale = self.scale();
        Some(Rect::new(
            banner.right() - 88.0 * scale,
            8.0 * scale,
            80.0 * scale,
            24.0 * scale,
        ))
    }

    /// When the readout was last started, by a zoom or a notice.
    fn readout_since(&self) -> Option<Instant> {
        match &self.notice {
            Some((_, since)) => Some(*since),
            None => self.zoom_changed,
        }
    }

    fn readout_opacity(&self) -> Option<f32> {
        let age = self.now - self.readout_since()?;
        let opacity = if age < READOUT_FADE_IN {
            age.as_secs_f64() / READOUT_FADE_IN.as_secs_f64()
        } else if age < READOUT_HOLD {
            1.0
        } else if age < READOUT_HOLD + READOUT_FADE_OUT {
            1.0 - (age - READOUT_HOLD).as_secs_f64() / READOUT_FADE_OUT.as_secs_f64()
        } else {
            return None;
        };
        Some(opacity as f32)
    }

    // The scene.

    /// What to draw for the current state, as of the last input.
    pub fn scene(&self) -> Scene {
        let scale = self.scale();
        let colours = theme_colours(self.dark);
        let (background, text) = (colours.background, colours.text);
        let mut items = Vec::new();
        let area = self.area();

        if self.set.is_empty() {
            items.push(Item::Text {
                text: "No images open".to_string(),
                rect: area,
                colour: text.with_alpha(0.6),
                size: 16.0 * scale,
                align: Align::Centre,
                bold: false,
            });
        }

        let tiles = self
            .compare
            .as_ref()
            .is_some_and(|compare| compare.layout == CompareLayout::Tiles);
        for pane in self.panes() {
            if tiles && Some(pane.image) == self.set.selected() {
                let tile = match pane.label {
                    Some((label, _)) => Rect::new(
                        pane.viewport.x,
                        pane.viewport.y,
                        pane.viewport.width,
                        label.bottom() - pane.viewport.y,
                    ),
                    None => pane.viewport,
                };
                items.push(Item::StrokeRect {
                    rect: tile,
                    colour: colours.accent,
                    width: 2.0 * scale,
                    dashed: false,
                });
            }
            self.draw_pane(&pane, text, background, &mut items);
        }

        if let Some(compare) = &self.compare
            && compare.layout == CompareLayout::Split
        {
            let x = self.divider_x(compare);
            items.push(Item::Line {
                from: Point::new(x, area.y),
                to: Point::new(x, area.bottom()),
                colour: WHITE,
                width: 2.0 * scale,
                round: false,
            });
        }

        // With no image shown, as when a paste finds nothing, a notice shows
        // at the bottom of the window.
        let readout = self.readout_opacity().and_then(|opacity| {
            let Some(pane) = self.selected_pane() else {
                let (notice, _) = self.notice.as_ref()?;
                return Some((opacity, area, notice.clone()));
            };
            let words = match &self.notice {
                Some((notice, _)) => notice.clone(),
                None => {
                    let frame = self.frame(&pane)?;
                    format!("{:.0}%", self.view(pane.image).zoom(frame) * 100.0)
                }
            };
            Some((opacity, pane.viewport, words))
        });
        if let Some((opacity, viewport, words)) = readout {
            // Wide enough for the zoom, or roughly for a notice's characters.
            let characters = words.chars().count() as f64;
            let (width, height) = ((characters * 8.0 + 32.0).max(80.0) * scale, 28.0 * scale);
            let rect = Rect::new(
                viewport.x + (viewport.width - width) / 2.0,
                viewport.bottom() - height - 16.0 * scale,
                width,
                height,
            );
            items.push(Item::FillRect {
                rect,
                colour: BLACK.with_alpha(0.6 * opacity),
            });
            items.push(Item::Text {
                text: words,
                rect,
                colour: WHITE.with_alpha(opacity),
                size: 14.0 * scale,
                align: Align::Centre,
                bold: false,
            });
        }

        if let Some(layout) = self.strip_layout() {
            let palette = Palette {
                background: colours.panel,
                text,
                accent: colours.accent,
            };
            let thumbnail = |image| self.images[&image].thumbnail;
            strip_items(
                &layout,
                self.set.selected(),
                &self.picked,
                thumbnail,
                palette,
                &mut items,
            );
            if let Some((button, hot)) = self.close_button() {
                close_button(button, hot, scale, &mut items);
            }
        }

        if let (Some(field), Some(note)) = (self.note_field(), &self.note) {
            let (fill, ink) = note_colours(self.dark);
            items.push(Item::FillRect {
                rect: field,
                colour: fill,
            });
            items.push(Item::StrokeRect {
                rect: field,
                colour: colours.accent,
                width: scale,
                dashed: false,
            });
            let padding = NOTE_PADDING * scale;
            let (words, colour) = if note.text.is_empty() {
                (NOTE_PROMPT.to_string(), ink.with_alpha(0.5))
            } else {
                (note.text.clone(), ink)
            };
            items.push(Item::Text {
                text: words,
                rect: Rect::new(
                    field.x + padding,
                    field.y,
                    (field.width - 2.0 * padding).max(0.0),
                    field.height,
                ),
                colour,
                size: 12.0 * scale,
                align: Align::Start,
                bold: false,
            });
        }

        if let (Some(banner), Some(done)) = (self.banner(), self.done_button()) {
            items.push(Item::FillRect {
                rect: banner,
                colour: CLOTH,
            });
            items.push(Item::Text {
                text: WAITING_TITLE.to_string(),
                rect: Rect::new(
                    12.0 * scale,
                    0.0,
                    (done.x - 24.0 * scale).max(0.0),
                    banner.height,
                ),
                colour: ON_CLOTH,
                size: 14.0 * scale,
                align: Align::Start,
                bold: false,
            });
            items.push(Item::FillRect {
                rect: done,
                colour: ON_CLOTH,
            });
            items.push(Item::Text {
                text: "Done".to_string(),
                rect: done,
                colour: CLOTH,
                size: 14.0 * scale,
                align: Align::Centre,
                bold: true,
            });
        }

        if self.shortcuts {
            self.shortcuts_items(&mut items);
        }

        Scene {
            size: self.size,
            background,
            items,
        }
    }

    /// The list of shortcuts: a panel in the middle of the window with the
    /// keys on the left and what they do on the right, shrunk to fit a small
    /// window.
    fn shortcuts_items(&self, items: &mut Vec<Item>) {
        let colours = theme_colours(self.dark);
        let scale = self.scale();
        // Column widths are estimated from character counts, as the model
        // cannot measure text; the renderer trims any text that overflows.
        let width_of = |text: &str| text.chars().count() as f64 * 0.55 * 14.0;
        let keys = SHORTCUTS
            .iter()
            .map(|(keys, _)| width_of(keys))
            .fold(0.0, f64::max);
        let actions = SHORTCUTS
            .iter()
            .map(|(_, action)| width_of(action))
            .fold(width_of(SHORTCUTS_TITLE), f64::max);
        let (padding, gap, title_row, row) = (20.0, 24.0, 36.0, 26.0);
        let width = 2.0 * padding + keys + gap + actions;
        let height = 2.0 * padding + title_row + SHORTCUTS.len() as f64 * row;
        let margin = 16.0 * scale;
        let room = |window: u32| (f64::from(window) - 2.0 * margin).max(0.0);
        let fit = scale
            .min(room(self.size.width) / width)
            .min(room(self.size.height) / height);

        let panel = Rect::new(
            (f64::from(self.size.width) - width * fit) / 2.0,
            (f64::from(self.size.height) - height * fit) / 2.0,
            width * fit,
            height * fit,
        );
        items.push(Item::FillRect {
            rect: panel,
            colour: colours.panel.with_alpha(0.95),
        });
        items.push(Item::StrokeRect {
            rect: panel,
            colour: colours.line,
            width: scale,
            dashed: false,
        });
        let left = panel.x + padding * fit;
        let top = panel.y + padding * fit;
        items.push(Item::Text {
            text: SHORTCUTS_TITLE.to_string(),
            rect: Rect::new(left, top, (keys + gap + actions) * fit, title_row * fit),
            colour: colours.text,
            size: 16.0 * fit,
            align: Align::Start,
            bold: true,
        });
        for (index, (shortcut, action)) in SHORTCUTS.iter().enumerate() {
            let y = top + (title_row + index as f64 * row) * fit;
            items.push(Item::Text {
                text: (*shortcut).to_string(),
                rect: Rect::new(left, y, keys * fit, row * fit),
                colour: colours.accent,
                size: 14.0 * fit,
                align: Align::Start,
                bold: false,
            });
            items.push(Item::Text {
                text: (*action).to_string(),
                rect: Rect::new(left + (keys + gap) * fit, y, actions * fit, row * fit),
                colour: colours.text,
                size: 14.0 * fit,
                align: Align::Start,
                bold: false,
            });
        }
    }

    fn draw_pane(&self, pane: &Pane, text: Colour, background: Colour, items: &mut Vec<Item>) {
        let scale = self.scale();
        let state = &self.images[&pane.image];
        if let Some(frame) = self.frame(pane) {
            let view = self.view(pane.image);
            let zoom = view.zoom(frame);
            items.push(Item::Image {
                image: pane.image,
                size: frame.image,
                transform: view.transform(frame),
                clip: pane.clip,
                interpolation: if zoom >= NEAREST_FROM {
                    Interpolation::Nearest
                } else {
                    Interpolation::Smooth
                },
            });
            for mark in self.marks.for_image(pane.image) {
                let whole = view.rect_to_client(frame, mark.rect.into());
                let Some(rect) = intersect(whole, pane.clip) else {
                    continue;
                };
                let selected = self.selected_mark == Some(mark.id);
                let colour = if selected { SELECTED_MARK } else { MARK };
                let width = if selected { 3.0 } else { 2.0 } * scale;
                outline(whole, pane.clip, colour, width, items);
                if !mark.note.is_empty() {
                    let label = note_label(rect, scale);
                    items.push(Item::FillRect {
                        rect: label,
                        colour: background.with_alpha(0.75),
                    });
                    items.push(Item::Text {
                        text: mark.note.clone(),
                        rect: label,
                        colour: text,
                        size: 12.0 * scale,
                        align: Align::Start,
                        bold: false,
                    });
                }
            }
            let pending = match (&self.note, self.gesture) {
                (
                    Some(Note {
                        target: NoteTarget::New { image, rect },
                        ..
                    }),
                    _,
                ) if *image == pane.image => Some(view.rect_to_client(frame, (*rect).into())),
                (
                    _,
                    Gesture::Draw {
                        image,
                        start,
                        current,
                        ..
                    },
                ) if image == pane.image => Some(Rect::spanning(start, current)),
                _ => None,
            };
            if let Some(rect) = pending.and_then(|rect| intersect(rect, pane.clip)) {
                items.push(Item::StrokeRect {
                    rect,
                    colour: MARK,
                    width: 2.0 * scale,
                    dashed: true,
                });
            }
        } else if let Some(error) = &state.error {
            items.push(Item::Text {
                text: error.message.clone(),
                rect: pane.viewport,
                colour: text,
                size: 14.0 * scale,
                align: Align::Centre,
                bold: false,
            });
        }
        if let Some((rect, align)) = pane.label
            && let Some(entry) = self.set.get(pane.image)
        {
            items.push(Item::Text {
                text: entry
                    .caption
                    .clone()
                    .unwrap_or_else(|| file_name(&entry.path)),
                rect,
                colour: text,
                size: 14.0 * scale,
                align,
                bold: false,
            });
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn distance(a: Point, b: Point) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// Draws a rectangle's outline as four lines, keeping only what lies inside
/// `clip`. A mark that runs past the edge of its pane, such as the split
/// view's divider or the window's edge, is cut off there rather than closed
/// along it.
fn outline(rect: Rect, clip: Rect, colour: Colour, width: f64, items: &mut Vec<Item>) {
    let half = width / 2.0;
    let within = |value: f64, low: f64, high: f64| (low..=high).contains(&value);
    let mut line = |from: Point, to: Point| {
        items.push(Item::Line {
            from,
            to,
            colour,
            width,
            round: false,
        });
    };
    // The horizontal edges reach over the corners, so the edges meet squarely.
    let (left, right) = (
        (rect.x - half).max(clip.x),
        (rect.right() + half).min(clip.right()),
    );
    for y in [rect.y, rect.bottom()] {
        if right > left && within(y, clip.y, clip.bottom()) {
            line(Point::new(left, y), Point::new(right, y));
        }
    }
    let (top, bottom) = (rect.y.max(clip.y), rect.bottom().min(clip.bottom()));
    for x in [rect.x, rect.right()] {
        if bottom > top && within(x, clip.x, clip.right()) {
            line(Point::new(x, top), Point::new(x, bottom));
        }
    }
}

/// Where a mark's note is drawn: a strip above the part of its box that is
/// visible, at least wide enough for a short note. Drawing and hit-testing
/// both place notes with this.
fn note_label(visible: Rect, scale: f64) -> Rect {
    Rect::new(
        visible.x,
        visible.y - 22.0 * scale,
        visible.width.max(200.0 * scale),
        20.0 * scale,
    )
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    (right > left && bottom > top).then(|| Rect::new(left, top, right - left, bottom - top))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_through_their_names() {
        for (key, name) in NAMED_KEYS {
            assert_eq!(key.to_string(), name);
            assert_eq!(name.parse::<Key>(), Ok(key));
        }
        assert_eq!("F2".parse::<Key>(), Ok(Key::Function(2)));
        assert_eq!(Key::Function(24).to_string(), "f24");
        assert_eq!("R".parse::<Key>(), Ok(Key::Char('r')));
        assert_eq!(Key::Char('0').to_string(), "0");
        assert!("f25".parse::<Key>().is_err());
        assert!("hyper".parse::<Key>().is_err());
        assert_eq!(serde_json::to_string(&Key::PageUp).unwrap(), "\"page_up\"");
        assert!(serde_json::from_str::<Key>("\"nope\"").is_err());
    }

    #[test]
    fn user_inputs_serialise_compactly() {
        let input = Input::Key {
            key: Key::Char('r'),
            modifiers: Modifiers::SHIFT,
        };
        let json = serde_json::to_string(&input).unwrap();
        assert_eq!(json, r#"{"type":"key","key":"r","shift":true}"#);
        assert_eq!(serde_json::from_str::<Input>(&json).unwrap(), input);

        let input: Input =
            serde_json::from_str(r#"{"type":"wheel","at":{"x":5,"y":6},"delta":-1,"ctrl":true}"#)
                .unwrap();
        assert_eq!(
            input,
            Input::Wheel {
                at: Point::new(5.0, 6.0),
                delta: -1.0,
                horizontal: false,
                modifiers: Modifiers::CTRL,
            }
        );
        let input: Input = serde_json::from_str(
            r#"{"type":"wheel","at":{"x":5,"y":6},"delta":1,"horizontal":true}"#,
        )
        .unwrap();
        assert_eq!(
            input,
            Input::Wheel {
                at: Point::new(5.0, 6.0),
                delta: 1.0,
                horizontal: true,
                modifiers: Modifiers::NONE,
            }
        );

        for input in [
            Input::PointerMove {
                at: Point::new(1.0, 2.0),
            },
            Input::PointerLeave,
            Input::PointerUp {
                button: Button::Left,
                at: Point::new(1.0, 2.0),
            },
            Input::DoubleClick {
                button: Button::Middle,
                at: Point::new(1.0, 2.0),
            },
            Input::Pinch {
                at: Point::new(1.0, 2.0),
                scale: 1.5,
            },
            Input::Resize {
                size: PixelSize::new(800, 600),
            },
            Input::Dpi { dpi: 144 },
            Input::Theme { dark: true },
            Input::CloseWindow,
            Input::Tick,
        ] {
            let json = serde_json::to_string(&input).unwrap();
            assert_eq!(serde_json::from_str::<Input>(&json).unwrap(), input);
        }
    }

    #[test]
    fn internal_inputs_cannot_be_sent_as_synthetic_input() {
        assert!(serde_json::to_string(&Input::Disconnected { id: RequestId(1) }).is_err());
        assert!(serde_json::from_str::<Input>(r#"{"type":"disconnected","id":1}"#).is_err());
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::model::geometry::Rotation;

    /// Recognises paths without touching the disk; any path containing
    /// "missing" does not exist.
    struct FakeFiles;

    impl Files for FakeFiles {
        fn canonical(&self, path: &Path) -> crate::Result<PathBuf> {
            if path.to_string_lossy().contains("missing") {
                Err(Error::new(ErrorCode::FileNotFound, "no such file"))
            } else {
                Ok(normalise(path))
            }
        }

        fn missing_codec(&self, path: &Path) -> Option<Error> {
            (path.extension()? == "webp")
                .then(|| Error::new(ErrorCode::CodecMissing, "needs the WebP codec"))
        }

        /// A path ending in "folder" holds three images, one ending in
        /// "empty" none, and one ending in "locked" cannot be listed.
        fn folder_images(&self, path: &Path) -> Option<crate::Result<Vec<PathBuf>>> {
            let name = path.file_name()?.to_string_lossy();
            if name.ends_with("folder") {
                Some(Ok(["1.png", "2.png", "10.png"]
                    .iter()
                    .map(|image| path.join(image))
                    .collect()))
            } else if name.ends_with("empty") {
                Some(Ok(Vec::new()))
            } else if name.ends_with("locked") {
                Some(Err(Error::new(ErrorCode::OpenFailed, "access denied")))
            } else {
                None
            }
        }
    }

    const WINDOW: PixelSize = PixelSize::new(800, 600);
    /// A window whose area above the thumbnail strip is [`WINDOW`].
    const TALL: PixelSize = PixelSize::new(800, 684);

    struct Session {
        app: App,
        now: Instant,
        next_request: u64,
    }

    /// A request to open `paths` into `group`, the first of them captioned
    /// with `captions` in order, selecting the file at `select`.
    fn open_request(
        paths: &[&str],
        group: Option<&str>,
        captions: &[&str],
        compare: bool,
        select: Option<usize>,
    ) -> Request {
        Request::Open {
            files: paths
                .iter()
                .enumerate()
                .map(|(index, path)| OpenFile {
                    path: PathBuf::from(path),
                    caption: captions.get(index).map(|caption| caption.to_string()),
                })
                .collect(),
            group: group.map(str::to_string),
            compare,
            activate: false,
            select,
        }
    }

    impl Session {
        fn new() -> Self {
            Session::with(Config {
                headless: true,
                size: WINDOW,
                dpi: 96,
                dark: true,
            })
        }

        /// A session in a [`TALL`] window, for tests with several images.
        fn tall() -> Self {
            Session::with(Config {
                headless: true,
                size: TALL,
                dpi: 96,
                dark: true,
            })
        }

        fn with(config: Config) -> Self {
            let now = Instant::now();
            Session {
                app: App::new(config, Box::new(FakeFiles), now),
                now,
                next_request: 1,
            }
        }

        fn send(&mut self, input: Input) -> Vec<Effect> {
            self.app.handle(input, self.now)
        }

        fn wait(&mut self, ms: u64) {
            self.now += Duration::from_millis(ms);
        }

        fn request(&mut self, request: Request) -> (RequestId, Vec<Effect>) {
            let id = RequestId(self.next_request);
            self.next_request += 1;
            (id, self.send(Input::Request { id, request }))
        }

        fn ask(&mut self, request: Request) -> crate::Result<Reply> {
            let (id, effects) = self.request(request);
            reply(&effects, id).expect("a reply")
        }

        fn open_with(
            &mut self,
            paths: &[&str],
            group: Option<&str>,
            compare: bool,
        ) -> (OpenReply, Vec<Effect>) {
            let (id, effects) = self.request(open_request(paths, group, &[], compare, None));
            match reply(&effects, id) {
                Some(Ok(Reply::Opened(opened))) => (opened, effects),
                other => panic!("{other:?}"),
            }
        }

        fn open(&mut self, paths: &[&str]) -> OpenReply {
            self.open_with(paths, None, false).0
        }

        /// The readout's text and opacity, if it shows: white text over a
        /// translucent black box of its own.
        fn readout(&self) -> Option<(String, f32)> {
            let scene = self.app.scene();
            scene.items.windows(2).find_map(|pair| match pair {
                [
                    Item::FillRect {
                        rect: under,
                        colour: box_colour,
                    },
                    Item::Text {
                        text, rect, colour, ..
                    },
                ] if under == rect
                    && *colour == WHITE.with_alpha(colour.a)
                    && *box_colour == BLACK.with_alpha(0.6 * colour.a) =>
                {
                    Some((text.clone(), colour.a))
                }
                _ => None,
            })
        }

        /// The readout's text, if it shows.
        fn readout_text(&self) -> Option<String> {
            self.readout().map(|(text, _)| text)
        }

        /// Where `image`'s thumbnail is in the strip.
        fn cell(&self, image: u32) -> Rect {
            let layout = self.app.strip_layout().expect("a strip");
            let cell = layout.cells.iter().find(|c| c.image == ImageId(image));
            cell.expect("a thumbnail").rect
        }

        fn decode(&mut self, image: u32, width: u32, height: u32) -> Vec<Effect> {
            self.send(Input::Decoded {
                image: ImageId(image),
                target: DecodeTarget::Full,
                size: PixelSize::new(width, height),
            })
        }

        fn list(&mut self) -> ListReply {
            match self.ask(Request::List) {
                Ok(Reply::List(list)) => list,
                other => panic!("{other:?}"),
            }
        }

        fn marks(&mut self) -> Vec<MarkInfo> {
            match self.ask(Request::Marks {
                wait: false,
                timeout_ms: None,
                clear: false,
            }) {
                Ok(Reply::Marks { marks }) => marks,
                other => panic!("{other:?}"),
            }
        }

        fn key(&mut self, key: Key) -> Vec<Effect> {
            self.key_with(key, Modifiers::NONE)
        }

        fn key_with(&mut self, key: Key, modifiers: Modifiers) -> Vec<Effect> {
            self.send(Input::Key { key, modifiers })
        }

        fn down(&mut self, button: Button, x: f64, y: f64) -> Vec<Effect> {
            self.send(Input::PointerDown {
                button,
                at: Point::new(x, y),
                modifiers: Modifiers::NONE,
            })
        }

        fn move_to(&mut self, x: f64, y: f64) -> Vec<Effect> {
            self.send(Input::PointerMove {
                at: Point::new(x, y),
            })
        }

        fn up(&mut self, button: Button, x: f64, y: f64) -> Vec<Effect> {
            self.send(Input::PointerUp {
                button,
                at: Point::new(x, y),
            })
        }

        fn drag(&mut self, button: Button, from: (f64, f64), to: (f64, f64)) -> Vec<Effect> {
            self.down(button, from.0, from.1);
            self.move_to(to.0, to.1);
            self.up(button, to.0, to.1)
        }

        fn mark(&mut self, from: (f64, f64), to: (f64, f64), note: &str) {
            self.drag(Button::Right, from, to);
            self.send(Input::NoteText { text: note.into() });
            self.key(Key::Enter);
        }

        fn selected(&mut self) -> Option<u32> {
            self.list().selected.map(|id| id.0)
        }

        fn view(&mut self) -> ViewInfo {
            self.list().view.expect("a view")
        }
    }

    fn reply(effects: &[Effect], id: RequestId) -> Option<crate::Result<Reply>> {
        effects.iter().find_map(|effect| match effect {
            Effect::Reply {
                id: replied,
                response,
            } if *replied == id => Some(response.clone().into()),
            _ => None,
        })
    }

    fn title(effects: &[Effect]) -> Option<&str> {
        effects.iter().find_map(|effect| match effect {
            Effect::SetTitle { title } => Some(title.as_str()),
            _ => None,
        })
    }

    fn texts(scene: &Scene) -> Vec<String> {
        scene
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn strokes(scene: &Scene) -> Vec<(Rect, bool)> {
        scene
            .items
            .iter()
            .filter_map(|item| match item {
                Item::StrokeRect { rect, dashed, .. } => Some((*rect, *dashed)),
                _ => None,
            })
            .collect()
    }

    /// The lines drawn, as their ends.
    fn lines(scene: &Scene) -> Vec<(Point, Point)> {
        scene
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Line { from, to, .. } => Some((*from, *to)),
                _ => None,
            })
            .collect()
    }

    /// Whether each edge of `rect` is drawn as a line, as a mark's outline is.
    fn outlined(scene: &Scene, rect: Rect) -> bool {
        let lines = lines(scene);
        let horizontal = |y: f64| {
            lines.iter().any(|(from, to)| {
                from.y == y && to.y == y && from.x <= rect.x && to.x >= rect.right()
            })
        };
        let vertical = |x: f64| {
            lines.iter().any(|(from, to)| {
                from.x == x && to.x == x && from.y <= rect.y && to.y >= rect.bottom()
            })
        };
        horizontal(rect.y)
            && horizontal(rect.bottom())
            && vertical(rect.x)
            && vertical(rect.right())
    }

    fn images(scene: &Scene) -> Vec<(u32, Rect)> {
        scene
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Image { image, clip, .. } => Some((image.0, *clip)),
                _ => None,
            })
            .collect()
    }

    fn three_images() -> Session {
        let mut session = Session::tall();
        session.open(&[
            r"C:\shots\one.png",
            r"C:\shots\two.png",
            r"C:\shots\three.png",
        ]);
        session.decode(1, 1600, 1200);
        session.decode(2, 400, 300);
        session.decode(3, 1600, 1200);
        session
    }

    #[test]
    fn a_missing_codec_is_reported_at_open_and_still_decoded() {
        let mut session = Session::new();
        let (opened, effects) = session.open_with(&[r"C:\a.webp", r"C:\b.png"], None, false);
        assert_eq!(opened.images.len(), 2);
        assert_eq!(opened.failed.len(), 1);
        assert_eq!(opened.failed[0].path, PathBuf::from(r"C:\a.webp"));
        assert_eq!(opened.failed[0].error.code, ErrorCode::CodecMissing);
        // It is shown, so it is decoded, and fails there too.
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Decode {
                image: ImageId(1),
                target: DecodeTarget::Fit { .. },
                ..
            }
        )));
    }

    #[test]
    fn a_whole_session() {
        let mut session = Session::new();
        let effects = session.send(Input::Resize { size: TALL });
        assert_eq!(title(&effects), Some("Seer"));
        assert_eq!(texts(&session.app.scene()), ["No images open"]);

        // Open three images.
        let opened = session.open(&[
            r"C:\shots\one.png",
            r"C:\shots\two.png",
            r"C:\shots\three.png",
        ]);
        let ids: Vec<u32> = opened.images.iter().map(|image| image.id.0).collect();
        assert_eq!(ids, [1, 2, 3]);
        assert!(opened.failed.is_empty());
        for (id, (width, height)) in [(1, (1600, 1200)), (2, (400, 300)), (3, (1600, 1200))] {
            session.decode(id, width, height);
        }
        let list = session.list();
        assert_eq!(list.images.len(), 3);
        assert!(
            list.images
                .iter()
                .all(|image| image.state == LoadState::Loaded)
        );
        assert_eq!(list.selected, Some(ImageId(1)));
        assert_eq!(
            images(&session.app.scene()),
            [(1, Rect::new(0.0, 0.0, 800.0, 600.0))]
        );

        // Navigate.
        let effects = session.key(Key::Right);
        assert!(effects.contains(&Effect::Redraw));
        assert_eq!(title(&effects), Some("two.png — 400 × 300 — Seer"));
        assert_eq!(session.selected(), Some(2));
        session.key(Key::End);
        assert_eq!(session.selected(), Some(3));
        session.key(Key::Right);
        assert_eq!(session.selected(), Some(3));
        session.key(Key::Home);
        assert_eq!(session.selected(), Some(1));

        // Zoom: fitted at 50%, then 100%, then in a step about the pointer.
        let view = session.view();
        assert!(view.fit);
        assert_eq!(view.zoom, 0.5);
        assert_eq!(view.visible, Rect::new(0.0, 0.0, 1600.0, 1200.0));
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        let view = session.view();
        assert_eq!((view.zoom, view.fit), (1.0, false));
        assert_eq!(view.visible, Rect::new(400.0, 300.0, 800.0, 600.0));
        session.send(Input::Wheel {
            at: Point::new(400.0, 300.0),
            delta: 1.0,
            horizontal: false,
            modifiers: Modifiers::CTRL,
        });
        assert_eq!(session.view().zoom, ZOOM_STEP);
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert!(session.view().fit);

        // Mark: drag, type a note, keep it.
        session.mark((100.0, 100.0), (300.0, 200.0), "the wrong title bar");
        let marks = session.marks();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].image, ImageId(1));
        assert_eq!(marks[0].path, PathBuf::from(r"C:\shots\one.png"));
        assert_eq!(marks[0].rect, PixelRect::new(200, 200, 400, 200));
        assert_eq!(marks[0].note, "the wrong title bar");

        // Close: the selected image with Ctrl+W, another by request.
        let effects = session.key_with(Key::Char('w'), Modifiers::CTRL);
        assert!(effects.contains(&Effect::CancelDecode { image: ImageId(1) }));
        assert!(effects.contains(&Effect::Unwatch { image: ImageId(1) }));
        assert_eq!(session.selected(), Some(2));
        assert!(session.marks().is_empty());
        let closed = session.ask(Request::Close {
            images: vec![ImageRef::Id(ImageId(3))],
        });
        assert_eq!(
            closed.unwrap(),
            Reply::Closed {
                closed: vec![ImageId(3)],
                not_found: vec![]
            }
        );
        session.key(Key::Delete);
        assert!(session.list().images.is_empty());
        assert_eq!(session.selected(), None);
        assert_eq!(texts(&session.app.scene()), ["No images open"]);

        // Close the window.
        let effects = session.send(Input::CloseWindow);
        assert_eq!(effects.last(), Some(&Effect::Quit));
    }

    #[test]
    fn opening_watches_decodes_and_flashes() {
        let mut session = Session::new();
        let (opened, effects) = session.open_with(&[r"C:\a.png"], None, false);
        let path = PathBuf::from(r"C:\a.png");
        assert!(!opened.images[0].existing);
        assert!(effects.contains(&Effect::Watch {
            image: ImageId(1),
            path: path.clone()
        }));
        assert!(effects.contains(&Effect::Decode {
            image: ImageId(1),
            path: path.clone(),
            target: DecodeTarget::Fit { within: WINDOW },
        }));
        assert!(effects.contains(&Effect::FlashTaskbar));
        assert_eq!(session.list().images[0].state, LoadState::Loading);
        assert!(session.list().view.is_none());

        let mut open = open_request(&[r"C:\b.png"], None, &["after"], false, None);
        let Request::Open { activate, .. } = &mut open else {
            unreachable!()
        };
        *activate = true;
        let (id, effects) = session.request(open);
        assert!(effects.contains(&Effect::Activate));
        assert!(reply(&effects, id).unwrap().is_ok());
        assert_eq!(session.list().images[1].caption.as_deref(), Some("after"));
    }

    #[test]
    fn opening_no_files_activates_only_when_asked() {
        let mut session = three_images();
        for activate in [false, true] {
            let (id, effects) = session.request(Request::Open {
                files: Vec::new(),
                group: None,
                compare: false,
                activate,
                select: None,
            });
            assert_eq!(effects.contains(&Effect::Activate), activate);
            assert!(!effects.contains(&Effect::FlashTaskbar));
            assert!(reply(&effects, id).unwrap().is_ok());
        }
        assert_eq!(session.list().images.len(), 3);
    }

    #[test]
    fn opening_an_image_again_selects_it() {
        let mut session = three_images();
        let (opened, effects) = session.open_with(
            &[r"c:\SHOTS\other\..\Two.PNG", r"C:\shots\missing.png"],
            None,
            false,
        );
        assert_eq!(opened.images.len(), 1);
        assert_eq!(opened.images[0].id, ImageId(2));
        assert!(opened.images[0].existing);
        assert_eq!(
            opened.failed[0].path,
            PathBuf::from(r"C:\shots\missing.png")
        );
        assert_eq!(opened.failed[0].error.code, ErrorCode::FileNotFound);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Decode { .. }))
        );
        assert_eq!(session.selected(), Some(2));
        assert_eq!(session.list().images.len(), 3);

        // Nothing opened: no focus change.
        let (_, effects) = session.open_with(&[r"C:\missing.png"], None, false);
        assert!(!effects.contains(&Effect::FlashTaskbar));
    }

    #[test]
    fn opening_selects_the_file_asked_for() {
        let mut session = Session::new();
        let open = |paths: &[&str], select| open_request(paths, None, &[], false, select);
        session.request(open(&[r"C:\01.png", r"C:\02.png", r"C:\03.png"], Some(1)));
        assert_eq!(session.selected(), Some(2));

        // A file asked for that cannot be opened selects the first opened.
        session.request(open(&[r"C:\missing.png", r"C:\04.png"], Some(0)));
        assert_eq!(session.selected(), Some(4));
    }

    #[test]
    fn a_folder_opens_the_images_in_it() {
        let mut session = Session::new();
        session.open(&[r"C:\shots\2.png"]);
        let (opened, effects) = session.open_with(
            &[r"C:\a.png", r"C:\shots\folder", r"C:\b.png"],
            Some("run"),
            false,
        );
        let paths: Vec<_> = opened.images.iter().map(|image| &image.path).collect();
        assert_eq!(
            paths,
            [
                r"C:\a.png",
                r"C:\shots\folder\1.png",
                r"C:\shots\folder\2.png",
                r"C:\shots\folder\10.png",
                r"C:\b.png",
            ]
            .map(PathBuf::from)
            .iter()
            .collect::<Vec<_>>()
        );
        assert!(opened.failed.is_empty());
        assert!(effects.contains(&Effect::Watch {
            image: opened.images[3].id,
            path: r"C:\shots\folder\10.png".into(),
        }));
        let list = session.list();
        assert!(
            list.images
                .iter()
                .all(|image| image.group.as_deref() == Some("run") || image.id == ImageId(1))
        );
        assert_eq!(session.selected(), Some(opened.images[0].id.0));

        // The folder's first image is selected when the folder is asked for.
        session.request(open_request(
            &[r"C:\c.png", r"C:\other\folder"],
            None,
            &[],
            false,
            Some(1),
        ));
        let list = session.list();
        let selected = list
            .images
            .iter()
            .find(|image| Some(image.id) == list.selected)
            .unwrap();
        assert_eq!(selected.path, PathBuf::from(r"C:\other\folder\1.png"));
    }

    #[test]
    fn a_folder_without_images_fails_to_open() {
        let mut session = Session::new();
        let (opened, effects) =
            session.open_with(&[r"C:\empty", r"C:\locked", r"C:\a.png"], None, false);
        assert_eq!(opened.images.len(), 1);
        let failures: Vec<_> = opened
            .failed
            .iter()
            .map(|failure| (failure.path.clone(), failure.error.code))
            .collect();
        assert_eq!(
            failures,
            [
                (PathBuf::from(r"C:\empty"), ErrorCode::NoImages),
                (PathBuf::from(r"C:\locked"), ErrorCode::OpenFailed),
            ]
        );
        assert!(effects.contains(&Effect::FlashTaskbar));

        // A caption cannot say which of a folder's images it belongs to.
        let (id, effects) =
            session.request(open_request(&[r"C:\folder"], None, &["all"], false, None));
        let Some(Ok(Reply::Opened(opened))) = reply(&effects, id) else {
            panic!("an open reply");
        };
        assert!(opened.images.is_empty());
        assert_eq!(opened.failed[0].error.code, ErrorCode::Usage);
        assert_eq!(session.list().images.len(), 1);
    }

    #[test]
    fn a_failed_image_is_retried_when_opened_again() {
        let mut session = Session::new();
        session.open(&[r"C:\bad.png"]);
        session.send(Input::DecodeFailed {
            image: ImageId(1),
            error: Error::new(ErrorCode::DecodeFailed, "not an image"),
        });
        let list = session.list();
        assert_eq!(list.images[0].state, LoadState::Failed);
        assert_eq!(
            list.images[0].error.as_ref().unwrap().message,
            "not an image"
        );
        assert!(texts(&session.app.scene()).contains(&"not an image".to_string()));

        let (_, effects) = session.open_with(&[r"C:\bad.png"], None, false);
        assert!(effects.contains(&Effect::Decode {
            image: ImageId(1),
            path: r"C:\bad.png".into(),
            target: DecodeTarget::Fit { within: WINDOW },
        }));
        let list = session.list();
        assert_eq!(list.images[0].state, LoadState::Loading);
        assert!(list.images[0].error.is_none());
    }

    #[test]
    fn previews_are_followed_by_full_decodes_of_shown_images() {
        let mut session = Session::new();
        session.open(&[r"C:\a.png", r"C:\b.png"]);
        let scaled = DecodeTarget::Fit { within: WINDOW };
        let full = |image| Effect::Decode {
            image: ImageId(image),
            path: if image == 1 { r"C:\a.png" } else { r"C:\b.png" }.into(),
            target: DecodeTarget::Full,
        };
        let effects = session.send(Input::Decoded {
            image: ImageId(1),
            target: scaled,
            size: PixelSize::new(4000, 3000),
        });
        assert!(effects.contains(&full(1)));
        assert!(effects.contains(&Effect::Redraw));
        assert_eq!(session.list().images[0].state, LoadState::Preview);
        // The second is not shown, so it waits for its full decode.
        let effects = session.send(Input::Decoded {
            image: ImageId(2),
            target: scaled,
            size: PixelSize::new(10, 10),
        });
        assert!(!effects.contains(&full(2)));
        let effects = session.key(Key::Right);
        assert!(effects.contains(&full(2)));
        assert!(!session.key(Key::Left).contains(&full(1)));

        session.decode(1, 4000, 3000);
        assert_eq!(session.list().images[0].state, LoadState::Loaded);
        // A late preview does not undo a full decode, and a thumbnail changes
        // nothing.
        session.send(Input::Decoded {
            image: ImageId(1),
            target: scaled,
            size: PixelSize::new(4000, 3000),
        });
        session.send(Input::Decoded {
            image: ImageId(1),
            target: DecodeTarget::Thumbnail {
                at_most: PixelSize::new(64, 64),
            },
            size: PixelSize::new(4000, 3000),
        });
        assert_eq!(session.list().images[0].state, LoadState::Loaded);
        // Results for closed images are ignored.
        session.decode(9, 1, 1);
        session.send(Input::DecodeFailed {
            image: ImageId(9),
            error: Error::unexpected("gone"),
        });
        session.send(Input::FileChanged { image: ImageId(9) });
        session.send(Input::FileMissing { image: ImageId(9) });
    }

    /// The decodes asked for, as (image, target, whether ahead of need),
    /// leaving out thumbnails, and the images whose decodes were cancelled
    /// and bitmaps evicted.
    #[derive(Debug, Default, PartialEq)]
    struct Decodes {
        asked: Vec<(u32, DecodeTarget, bool)>,
        cancelled: Vec<u32>,
        evicted: Vec<u32>,
    }

    fn decodes(effects: &[Effect]) -> Decodes {
        let mut decodes = Decodes::default();
        for effect in effects {
            match effect {
                Effect::Decode {
                    target: DecodeTarget::Thumbnail { .. },
                    ..
                } => {}
                Effect::Decode { image, target, .. } => {
                    decodes.asked.push((image.0, *target, false));
                }
                Effect::Prefetch { image, target, .. } => {
                    decodes.asked.push((image.0, *target, true));
                }
                Effect::CancelDecode { image } => decodes.cancelled.push(image.0),
                Effect::Evict { image } => decodes.evicted.push(image.0),
                _ => {}
            }
        }
        decodes
    }

    fn states(session: &mut Session) -> Vec<LoadState> {
        session
            .list()
            .images
            .iter()
            .map(|image| image.state)
            .collect()
    }

    #[test]
    fn the_shown_image_is_decoded_first_and_its_neighbours_ahead() {
        let mut session = Session::new();
        let fit = DecodeTarget::Fit { within: WINDOW };
        let full = DecodeTarget::Full;
        let paths = [r"C:\1.png", r"C:\2.png", r"C:\3.png", r"C:\4.png"];
        let (_, effects) = session.open_with(&paths, None, false);
        assert_eq!(
            decodes(&effects).asked,
            [(1, fit, false), (2, fit, true)],
            "only the shown image and its neighbour"
        );

        // A neighbour's preview is followed by its full decode, still ahead
        // of need.
        let effects = session.send(Input::Decoded {
            image: ImageId(2),
            target: fit,
            size: PixelSize::new(1600, 1200),
        });
        assert_eq!(decodes(&effects).asked, [(2, full, true)]);
        // Nothing is asked for twice.
        assert_eq!(
            decodes(&session.key_with(Key::Char('0'), Modifiers::CTRL)),
            Decodes::default()
        );

        // Moving to it asks for its full decode at once in place of the
        // queued one, and decodes the next neighbour ahead.
        let effects = session.key(Key::Right);
        assert_eq!(
            decodes(&effects),
            Decodes {
                asked: vec![(2, full, false), (3, fit, true)],
                cancelled: vec![2],
                evicted: vec![],
            }
        );

        // Jumping away cancels what is no longer needed, 1's preview and 2's
        // full decode, and keeps 3's preview, as 3 is next to 4.
        let effects = session.key(Key::End);
        assert_eq!(decodes(&effects).cancelled, [1, 2]);
        assert_eq!(decodes(&effects).asked, [(4, fit, false)]);
        assert_eq!(
            states(&mut session)[..2],
            [LoadState::Loading, LoadState::Preview]
        );

        // A cancelled image is asked for again when it is needed again.
        let effects = session.key(Key::Home);
        assert_eq!(decodes(&effects).asked, [(1, fit, false), (2, full, true)]);
    }

    #[test]
    fn a_lost_device_decodes_again_only_what_is_needed() {
        let mut session = Session::new();
        let fit = DecodeTarget::Fit { within: WINDOW };
        let paths = [r"C:\1.png", r"C:\2.png", r"C:\3.png", r"C:\4.png"];
        session.open_with(&paths, None, false);
        for image in [1, 2, 4] {
            session.decode(image, 100, 100);
        }
        session.send(Input::Decoded {
            image: ImageId(1),
            target: DecodeTarget::Thumbnail {
                at_most: PixelSize::new(64, 48),
            },
            size: PixelSize::new(100, 100),
        });
        // 3 has a preview decode under way.
        session.key(Key::Right);
        assert_eq!(
            states(&mut session),
            [
                LoadState::Loaded,
                LoadState::Loaded,
                LoadState::Loading,
                LoadState::Loaded
            ]
        );
        let effects = session.send(Input::DeviceLost);
        // 2 is shown and 1 next to it; 3's decode is still under way, and 4
        // stays unloaded until it is needed.
        assert_eq!(
            decodes(&effects),
            Decodes {
                asked: vec![(2, fit, false), (1, fit, true)],
                cancelled: vec![],
                evicted: vec![],
            }
        );
        assert_eq!(states(&mut session), [LoadState::Loading; 4]);
        // Only the thumbnail that had been decoded is asked for again.
        assert_eq!(thumbnails_asked(&effects), [1]);
    }

    #[test]
    fn images_beyond_the_budget_are_evicted_least_recently_shown_first() {
        let mut session = Session::new();
        // Each full decode below takes 100 × 100 × 4 bytes.
        session.app.set_cache_budget(100_000);
        let paths = [
            r"C:\1.png",
            r"C:\2.png",
            r"C:\3.png",
            r"C:\4.png",
            r"C:\5.png",
        ];
        session.open(&paths);
        session.decode(1, 100, 100);
        session.decode(2, 100, 100);
        // 3 is neither shown nor next to the shown image, so it goes at once.
        assert_eq!(decodes(&session.decode(3, 100, 100)).evicted, [3]);
        assert_eq!(states(&mut session)[2], LoadState::Loading);
        assert_eq!(
            session.list().images[2].size,
            Some(PixelSize::new(100, 100))
        );

        // Moving on decodes 3 again. The shown image and its neighbours stay
        // even over the budget.
        let effects = session.key(Key::Right);
        assert_eq!(
            decodes(&effects).asked,
            [(3, DecodeTarget::Fit { within: WINDOW }, true)]
        );
        assert!(decodes(&session.decode(3, 100, 100)).evicted.is_empty());
        // Moving on again evicts what was shown longest ago.
        let effects = session.key(Key::Right);
        assert_eq!(decodes(&effects).evicted, [1]);
        assert_eq!(states(&mut session)[0], LoadState::Loading);

        // Closing an image drops its decodes and its bitmap.
        let effects = session.key(Key::Delete);
        assert!(decodes(&effects).cancelled.contains(&3));
        assert_eq!(decodes(&effects).evicted, [3]);
    }

    #[test]
    fn an_animation_costs_every_frame_it_holds() {
        let mut session = Session::new();
        // One 100 × 100 frame takes 40 000 bytes; three fit, but not four.
        session.app.set_cache_budget(130_000);
        session.open(&[r"C:\1.gif", r"C:\2.png", r"C:\3.png"]);
        session.decode(1, 100, 100);
        session.decode(2, 100, 100);
        session.key(Key::Right);
        session.decode(3, 100, 100);
        // 1 is a neighbour of 2, so it stays whatever it costs.
        let effects = session.send(Input::Animated {
            image: ImageId(1),
            frames: 2,
        });
        assert!(decodes(&effects).evicted.is_empty());
        // Once it is not, its frames push the cache over the budget.
        let effects = session.key(Key::Right);
        assert_eq!(decodes(&effects).evicted, [1]);
        // An image that is gone costs nothing.
        session.send(Input::Animated {
            image: ImageId(9),
            frames: 2,
        });
    }

    #[test]
    fn an_empty_window_decodes_in_full() {
        let mut session = Session::with(Config {
            headless: false,
            size: PixelSize::new(0, 0),
            dpi: 0,
            dark: false,
        });
        let (_, effects) = session.open_with(&[r"C:\a.png"], None, false);
        assert!(effects.contains(&Effect::Decode {
            image: ImageId(1),
            path: r"C:\a.png".into(),
            target: DecodeTarget::Full,
        }));
        let effects = session.send(Input::Decoded {
            image: ImageId(1),
            target: DecodeTarget::Fit {
                within: PixelSize::new(1, 1),
            },
            size: PixelSize::new(10, 10),
        });
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Decode { .. }))
        );
        assert_eq!(session.app.scene().background, LIGHT.background);
    }

    #[test]
    fn file_changes_reload_and_report_missing_files() {
        let mut session = three_images();
        session.send(Input::FileMissing { image: ImageId(1) });
        assert!(session.list().images[0].missing);
        let effects = session.send(Input::FileChanged { image: ImageId(1) });
        assert!(effects.contains(&Effect::Decode {
            image: ImageId(1),
            path: r"C:\shots\one.png".into(),
            target: DecodeTarget::Full,
        }));
        assert!(!session.list().images[0].missing);
    }

    #[test]
    fn a_changed_file_is_decoded_again_once_shown_or_next_to_the_selection() {
        let mut session = Session::new();
        session.open(&[r"C:\1.png", r"C:\2.png", r"C:\3.png", r"C:\4.png"]);
        for image in 1..=3 {
            session.decode(image, 100, 100);
        }
        let full = DecodeTarget::Full;
        let mut changed = |image| {
            decodes(&session.send(Input::FileChanged {
                image: ImageId(image),
            }))
        };

        // The shown image is decoded again at once, its neighbour ahead of
        // need.
        assert_eq!(changed(1).asked, [(1, full, false)]);
        assert_eq!(changed(2).asked, [(2, full, true)]);
        // A change while the decode is queued asks for it again.
        assert_eq!(
            changed(2),
            Decodes {
                asked: vec![(2, full, true)],
                cancelled: vec![2],
                evicted: vec![],
            }
        );
        // One further away keeps its old pixels until it comes into range,
        // and one never decoded has nothing to reload.
        assert_eq!(changed(3), Decodes::default());
        assert_eq!(changed(4), Decodes::default());
        assert_eq!(
            states(&mut session),
            [
                LoadState::Preview,
                LoadState::Preview,
                LoadState::Preview,
                LoadState::Loading
            ]
        );

        // Moving on brings 3 next to the selection, so its new file is
        // decoded ahead.
        let effects = session.key(Key::Right);
        assert!(decodes(&effects).asked.contains(&(3, full, true)));
    }

    #[test]
    fn the_title_shows_name_size_and_caption_and_changes_only_when_needed() {
        let mut session = Session::new();
        session.request(open_request(
            &[r"C:\shots\after.png"],
            None,
            &["after the fix"],
            false,
            None,
        ));
        let effects = session.decode(1, 640, 480);
        assert_eq!(
            title(&effects),
            Some("after.png — 640 × 480 — after the fix — Seer")
        );
        assert_eq!(
            session.app.title(),
            "after.png — 640 × 480 — after the fix — Seer"
        );
        assert_eq!(title(&session.key(Key::Right)), None);
    }

    #[test]
    fn closing_by_path_id_group_and_all() {
        let mut session = Session::new();
        session.open_with(&[r"C:\a.png", r"C:\b.png"], Some("pair"), false);
        session.open(&[r"C:\c.png", r"C:\d.png"]);
        let closed = session.ask(Request::Close {
            images: vec![
                ImageRef::Path(r"c:\A.PNG".into()),
                ImageRef::Id(ImageId(1)),
                ImageRef::Id(ImageId(42)),
                ImageRef::Path(r"C:\missing.png".into()),
            ],
        });
        assert_eq!(
            closed.unwrap(),
            Reply::Closed {
                closed: vec![ImageId(1)],
                not_found: vec![
                    ImageRef::Id(ImageId(42)),
                    ImageRef::Path(r"C:\missing.png".into())
                ],
            }
        );
        let cleared = session.ask(Request::Clear {
            group: "pair".into(),
        });
        assert_eq!(
            cleared.unwrap(),
            Reply::Closed {
                closed: vec![ImageId(2)],
                not_found: vec![]
            }
        );
        let all = session.ask(Request::CloseAll);
        assert_eq!(
            all.unwrap(),
            Reply::Closed {
                closed: vec![ImageId(3), ImageId(4)],
                not_found: vec![]
            }
        );
        // Nothing to close.
        session.key(Key::Delete);
        session.key_with(Key::Char('w'), Modifiers::CTRL);
        assert!(session.list().images.is_empty());
    }

    #[test]
    fn the_note_field_follows_the_theme() {
        let mut session = three_images();
        session.drag(Button::Right, (300.0, 200.0), (100.0, 100.0));
        let field = Rect::new(308.0, 100.0, 240.0, 28.0);
        let fill = |session: &Session| {
            session
                .app
                .scene()
                .items
                .iter()
                .find_map(|item| match item {
                    Item::FillRect { rect, colour } if *rect == field => Some(*colour),
                    _ => None,
                })
        };
        assert!(session.app.dark());
        assert_eq!(fill(&session), Some(note_colours(true).0));
        let effects = session.send(Input::Theme { dark: false });
        assert!(effects.contains(&Effect::Redraw));
        assert!(!session.app.dark());
        assert_eq!(fill(&session), Some(note_colours(false).0));
        assert_ne!(note_colours(true), note_colours(false));
    }

    #[test]
    fn the_frame_takes_the_panel_and_fades_its_title_in_the_background() {
        let mut session = three_images();
        for dark in [true, false] {
            session.send(Input::Theme { dark });
            let scene = session.app.scene();
            let colours = theme_colours(dark);
            let active = frame_colours(dark, true);
            let inactive = frame_colours(dark, false);
            // The title bar is the panel colour, as the strip is, active or
            // not, apart from the background, with a border apart from it.
            assert_eq!(scene.background, colours.background);
            assert_eq!(active.caption, colours.panel);
            assert_eq!(inactive.caption, colours.panel);
            assert_ne!(active.caption, scene.background);
            assert!(scene.items.iter().any(
                |item| matches!(item, Item::FillRect { colour, .. } if *colour == colours.panel)
            ));
            assert_eq!(active.border, inactive.border);
            assert_ne!(active.border, active.caption);
            // The title is in the viewer's text colour while active, and
            // fades towards the bar while in the background.
            assert_eq!(active.text, note_colours(dark).1);
            let distance = |a: Colour, b: Colour| (a.r - b.r).abs();
            assert!(
                distance(inactive.text, active.caption) < distance(active.text, active.caption)
            );
        }
        assert_ne!(frame_colours(true, true), frame_colours(false, true));
    }

    #[test]
    fn text_and_outlines_stand_out_from_what_they_sit_on() {
        // WCAG's contrast ratio between two colours.
        fn contrast(a: Colour, b: Colour) -> f32 {
            let channel = |c: f32| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            let luminance =
                |c: Colour| 0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b);
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        }
        for dark in [true, false] {
            let colours = theme_colours(dark);
            for fill in [colours.background, colours.panel, colours.field] {
                assert!(contrast(colours.text, fill) >= 7.0);
                assert!(contrast(colours.accent, fill) >= 3.0);
            }
            assert!(contrast(colours.faint, colours.panel) >= 3.0);
        }
        assert!(contrast(ON_CLOTH, CLOTH) >= 7.0);
        assert_ne!(theme_colours(true).accent, theme_colours(false).accent);
    }

    #[test]
    fn a_mark_is_made_in_image_pixels_at_any_zoom_and_rotation() {
        let mut session = three_images();
        // Fitted at 50%.
        let effects = session.drag(Button::Right, (300.0, 200.0), (100.0, 100.0));
        assert!(effects.contains(&Effect::ShowNoteField {
            rect: Rect::new(308.0, 100.0, 240.0, 28.0),
            text: String::new(),
        }));
        assert!(
            strokes(&session.app.scene()).contains(&(Rect::new(100.0, 100.0, 200.0, 100.0), true))
        );
        // The scene draws the field's box, with a prompt until something is
        // typed, and the window is told what is typed.
        let field = Rect::new(308.0, 100.0, 240.0, 28.0);
        let scene = session.app.scene();
        assert!(strokes(&scene).contains(&(field, false)));
        assert!(texts(&scene).contains(&NOTE_PROMPT.to_string()));
        let effects = session.send(Input::NoteText { text: "a".into() });
        assert_eq!(
            effects,
            [
                Effect::Redraw,
                Effect::ShowNoteField {
                    rect: field,
                    text: "a".into()
                }
            ]
        );
        assert!(!texts(&session.app.scene()).contains(&NOTE_PROMPT.to_string()));
        let effects = session.key(Key::Enter);
        assert!(effects.contains(&Effect::HideNoteField));
        let scene = session.app.scene();
        assert!(outlined(&scene, Rect::new(100.0, 100.0, 200.0, 100.0)));
        assert!(!strokes(&scene).contains(&(field, false)));
        assert!(texts(&scene).contains(&"a".to_string()));

        // At 100%, the window's top-left is the image's (400, 300).
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        session.mark((0.0, 0.0), (100.0, 50.0), "b");
        // Turned clockwise, a drag right and down runs down and left in the
        // image.
        session.key(Key::Char('r'));
        assert_eq!(session.view().rotation, Rotation::Clockwise90);
        session.mark((400.0, 300.0), (500.0, 350.0), "c");
        let rects: Vec<PixelRect> = session.marks().iter().map(|mark| mark.rect).collect();
        assert_eq!(
            rects,
            [
                PixelRect::new(200, 200, 400, 200),
                PixelRect::new(400, 300, 100, 50),
                PixelRect::new(800, 500, 50, 100),
            ]
        );
        session.key_with(Key::Char('r'), Modifiers::SHIFT);
        assert_eq!(session.view().rotation, Rotation::None);
    }

    #[test]
    fn the_note_field_moves_with_the_view_and_stays_in_the_window() {
        let mut session = three_images();
        let effects = session.drag(Button::Right, (700.0, 500.0), (790.0, 590.0));
        assert!(effects.contains(&Effect::ShowNoteField {
            rect: Rect::new(452.0, 500.0, 240.0, 28.0),
            text: String::new(),
        }));
        session.send(Input::NoteText { text: "x".into() });
        let effects = session.send(Input::Wheel {
            at: Point::new(400.0, 300.0),
            delta: 1.0,
            horizontal: false,
            modifiers: Modifiers::CTRL,
        });
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::ShowNoteField { text, .. } if text == "x"))
        );
        // Keys other than Enter and Escape go to the field, not the viewer.
        session.key(Key::Right);
        assert_eq!(session.selected(), Some(1));
        // Escape discards the new mark.
        let effects = session.key(Key::Escape);
        assert!(effects.contains(&Effect::HideNoteField));
        assert!(session.marks().is_empty());
    }

    #[test]
    fn a_short_or_empty_drag_makes_no_mark() {
        let mut session = three_images();
        session.drag(Button::Right, (100.0, 100.0), (101.0, 101.0));
        assert!(session.app.note.is_none());
        // Entirely beside the image (fitted 400 × 300 is centred).
        session.key(Key::Right);
        session.drag(Button::Right, (10.0, 10.0), (100.0, 100.0));
        assert!(session.app.note.is_none());
        // On an image that has not been decoded, nothing is drawn.
        session.open(&[r"C:\new.png"]);
        session.drag(Button::Right, (10.0, 10.0), (100.0, 100.0));
        assert!(session.app.note.is_none());
        assert!(session.marks().is_empty());
    }

    #[test]
    fn mark_mode_draws_with_the_left_button() {
        let mut session = three_images();
        let effects = session.key(Key::Char('m'));
        assert!(effects.contains(&Effect::SetCursor {
            cursor: Cursor::Crosshair
        }));
        assert!(session.app.mark_mode());
        session.mark((100.0, 100.0), (300.0, 200.0), "left");
        assert_eq!(session.marks().len(), 1);
        // Escape abandons a drag in progress, then leaves mark mode.
        session.down(Button::Left, 10.0, 10.0);
        session.move_to(50.0, 50.0);
        session.key(Key::Escape);
        session.up(Button::Left, 50.0, 50.0);
        assert!(session.app.mark_mode());
        let effects = session.key(Key::Escape);
        assert!(effects.contains(&Effect::SetCursor {
            cursor: Cursor::Arrow
        }));
        assert!(!session.app.mark_mode());
        // M also leaves it, abandoning a drag.
        session.key(Key::Char('m'));
        session.down(Button::Left, 10.0, 10.0);
        session.key(Key::Char('m'));
        assert_eq!(session.app.gesture, Gesture::Idle);
    }

    #[test]
    fn marks_are_selected_deleted_and_their_notes_edited() {
        let mut session = three_images();
        session.mark((100.0, 100.0), (300.0, 200.0), "first");
        session.mark((400.0, 300.0), (500.0, 400.0), "second");
        // A click selects the mark under it.
        session.down(Button::Left, 150.0, 150.0);
        session.up(Button::Left, 150.0, 150.0);
        assert_eq!(session.app.selected_mark, Some(MarkId(1)));
        let scene = session.app.scene();
        assert!(outlined(&scene, Rect::new(100.0, 100.0, 200.0, 100.0)));
        assert!(scene.items.iter().any(|item| matches!(
            item,
            Item::Line { from, colour, .. } if *colour == SELECTED_MARK && from.y == 100.0
        )));
        // F2 reopens its note; Escape leaves it as it was.
        let effects = session.key(Key::Function(2));
        assert!(effects.contains(&Effect::ShowNoteField {
            rect: Rect::new(308.0, 100.0, 240.0, 28.0),
            text: "first".into(),
        }));
        session.send(Input::NoteText {
            text: "changed".into(),
        });
        session.key(Key::Escape);
        assert_eq!(session.marks()[0].note, "first");
        // A double-click reopens it; Enter keeps the change.
        session.down(Button::Left, 450.0, 350.0);
        session.send(Input::DoubleClick {
            button: Button::Left,
            at: Point::new(450.0, 350.0),
        });
        session.up(Button::Left, 450.0, 350.0);
        session.send(Input::NoteText {
            text: "edited".into(),
        });
        session.key(Key::Enter);
        assert_eq!(session.marks()[1].note, "edited");
        assert_eq!(session.app.selected_mark, Some(MarkId(2)));
        // Delete removes the selected mark, not the image.
        session.key(Key::Delete);
        assert_eq!(session.marks().len(), 1);
        assert_eq!(session.list().images.len(), 3);
        // A right click on a mark selects it; Escape clears a selection.
        session.drag(Button::Right, (150.0, 150.0), (150.0, 150.0));
        assert_eq!(session.app.selected_mark, Some(MarkId(1)));
        session.key(Key::Escape);
        assert_eq!(session.app.selected_mark, None);
        // Double-clicks elsewhere, or with another button, do nothing.
        session.send(Input::DoubleClick {
            button: Button::Left,
            at: Point::new(700.0, 50.0),
        });
        session.send(Input::DoubleClick {
            button: Button::Right,
            at: Point::new(150.0, 150.0),
        });
        assert!(session.app.note.is_none());
        // F2 without a selected mark does nothing.
        session.key(Key::Function(2));
        assert!(session.app.note.is_none());
        // Moving to another image drops the selection.
        session.down(Button::Left, 150.0, 150.0);
        session.up(Button::Left, 150.0, 150.0);
        session.key(Key::Right);
        assert_eq!(session.app.selected_mark, None);
    }

    #[test]
    fn a_note_selects_and_edits_its_mark_like_its_box() {
        let mut session = three_images();
        session.mark((100.0, 100.0), (300.0, 200.0), "first");
        session.mark((400.0, 300.0), (500.0, 400.0), "second");
        session.mark((100.0, 400.0), (200.0, 500.0), "");
        let visible = session.view().visible;
        // The note is drawn in a strip above the box, wider than a narrow box.
        let label = Rect::new(400.0, 278.0, 200.0, 20.0);
        assert!(session.app.scene().items.iter().any(|item| matches!(
            item,
            Item::Text { text, rect, .. } if text == "second" && *rect == label
        )));
        // Pressing the note selects the mark; dragging from it neither pans
        // nor draws.
        session.drag(Button::Left, (550.0, 288.0), (650.0, 350.0));
        assert_eq!(session.app.selected_mark, Some(MarkId(2)));
        assert_eq!(session.view().visible, visible);
        session.drag(Button::Right, (150.0, 88.0), (250.0, 150.0));
        assert_eq!(session.app.selected_mark, Some(MarkId(1)));
        assert!(session.app.note.is_none());
        session.key(Key::Char('m'));
        session.drag(Button::Left, (550.0, 288.0), (650.0, 350.0));
        session.key(Key::Char('m'));
        assert_eq!(session.app.selected_mark, Some(MarkId(2)));
        assert!(session.app.note.is_none());
        assert_eq!(session.marks().len(), 3);
        // A mark without a note has nothing above it to press.
        session.down(Button::Left, 150.0, 388.0);
        session.up(Button::Left, 150.0, 388.0);
        assert_eq!(session.app.selected_mark, None);
        // Double-clicking the note opens it for editing.
        session.down(Button::Left, 150.0, 88.0);
        session.send(Input::DoubleClick {
            button: Button::Left,
            at: Point::new(150.0, 88.0),
        });
        session.up(Button::Left, 150.0, 88.0);
        session.send(Input::NoteText {
            text: "edited".into(),
        });
        session.key(Key::Enter);
        assert_eq!(session.marks()[0].note, "edited");
        assert_eq!(session.app.selected_mark, Some(MarkId(1)));
    }

    #[test]
    fn pressing_elsewhere_keeps_an_open_note() {
        let mut session = three_images();
        session.drag(Button::Right, (100.0, 100.0), (300.0, 200.0));
        session.send(Input::NoteText {
            text: "kept".into(),
        });
        session.down(Button::Left, 700.0, 500.0);
        session.up(Button::Left, 700.0, 500.0);
        assert_eq!(session.marks()[0].note, "kept");
    }

    #[test]
    fn dragging_pans_and_a_second_button_is_ignored() {
        let mut session = three_images();
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        session.down(Button::Left, 400.0, 300.0);
        // A small movement is not yet a drag.
        assert!(session.move_to(402.0, 300.0).is_empty());
        assert_eq!(session.view().visible.x, 400.0);
        let effects = session.move_to(450.0, 350.0);
        assert!(effects.contains(&Effect::SetCursor {
            cursor: Cursor::Move
        }));
        assert!(effects.contains(&Effect::Redraw));
        session.down(Button::Right, 450.0, 350.0);
        session.up(Button::Right, 450.0, 350.0);
        session.up(Button::Left, 450.0, 350.0);
        assert_eq!(
            session.view().visible,
            Rect::new(350.0, 250.0, 800.0, 600.0)
        );
        assert!(session.app.note.is_none());
        // The middle button pans too, and a press outside any image does
        // nothing.
        session.drag(Button::Middle, (450.0, 350.0), (400.0, 300.0));
        assert_eq!(
            session.view().visible,
            Rect::new(400.0, 300.0, 800.0, 600.0)
        );
        session.down(Button::Left, 900.0, 900.0);
        assert_eq!(session.app.gesture, Gesture::Idle);
        // Closing the image being dragged ends the drag.
        session.down(Button::Left, 400.0, 300.0);
        let closed = session.ask(Request::Close {
            images: vec![ImageRef::Id(ImageId(1))],
        });
        assert!(closed.is_ok());
        assert_eq!(session.app.gesture, Gesture::Idle);
        assert_eq!(session.app.set().len(), 2);
        assert!(session.app.marks().is_empty());
    }

    fn wheel(session: &mut Session, delta: f64, horizontal: bool, modifiers: Modifiers) {
        session.send(Input::Wheel {
            at: Point::new(400.0, 300.0),
            delta,
            horizontal,
            modifiers,
        });
    }

    #[test]
    fn the_wheel_scrolls_and_ctrl_wheel_zooms() {
        let mut session = three_images();
        // A fitted image has nowhere to scroll to.
        wheel(&mut session, -1.0, false, Modifiers::NONE);
        assert!(session.view().fit);
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        let start = session.view().visible;
        // Turning the wheel towards the user scrolls down.
        wheel(&mut session, -1.0, false, Modifiers::NONE);
        let visible = session.view().visible;
        assert_eq!((visible.x, visible.y), (start.x, start.y + WHEEL_SCROLL));
        // With Shift, turning it away scrolls left.
        wheel(&mut session, 1.0, false, Modifiers::SHIFT);
        let visible = session.view().visible;
        assert_eq!(
            (visible.x, visible.y),
            (start.x - WHEEL_SCROLL, start.y + WHEEL_SCROLL)
        );
        // Tilting it right scrolls right.
        wheel(&mut session, 2.0, true, Modifiers::NONE);
        let visible = session.view().visible;
        assert_eq!(
            (visible.x, visible.y),
            (start.x + WHEEL_SCROLL, start.y + WHEEL_SCROLL)
        );
        assert_eq!(session.view().zoom, 1.0);
        wheel(&mut session, 1.0, false, Modifiers::CTRL);
        assert_eq!(session.view().zoom, ZOOM_STEP);
    }

    #[test]
    fn ctrl_b_fits_and_a_second_press_returns_to_the_zoom_before() {
        let mut session = three_images();
        // Pressed on a fitted image with nothing to return to, it does nothing.
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert!(session.view().fit);
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        wheel(&mut session, -2.0, false, Modifiers::NONE);
        let before = session.view();
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert!(session.view().fit);
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert_eq!(session.view(), before);
        // What it returns to belongs to the image it fitted.
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        session.key(Key::Right);
        session.key(Key::Left);
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert_eq!(session.view(), before);
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        session.key(Key::Right);
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert!(session.view().fit);
    }

    #[test]
    fn space_with_the_arrow_keys_scrolls_and_does_not_navigate() {
        let mut session = three_images();
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        let start = session.view().visible;
        let space = Modifiers {
            space: true,
            ..Modifiers::NONE
        };
        session.key_with(Key::Right, space);
        session.key_with(Key::Down, space);
        session.key_with(Key::Down, space);
        let visible = session.view().visible;
        assert!((visible.x - start.x - KEY_SCROLL).abs() < 1e-9);
        assert!((visible.y - start.y - 2.0 * KEY_SCROLL).abs() < 1e-9);
        // With Ctrl too, ten times as far.
        session.key_with(
            Key::Left,
            Modifiers {
                ctrl: true,
                ..space
            },
        );
        session.key_with(Key::Up, space);
        let visible = session.view().visible;
        assert!((visible.x - start.x + 9.0 * KEY_SCROLL).abs() < 1e-9);
        assert!((visible.y - start.y - KEY_SCROLL).abs() < 1e-9);
        assert_eq!(session.selected(), Some(1));
    }

    #[test]
    fn space_drag_pans_with_either_button() {
        let mut session = three_images();
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        let space = Modifiers {
            space: true,
            ..Modifiers::NONE
        };
        let start = session.view().visible;
        for button in [Button::Right, Button::Left] {
            session.send(Input::PointerDown {
                button,
                at: Point::new(400.0, 300.0),
                modifiers: space,
            });
            session.move_to(390.0, 300.0);
            session.up(button, 390.0, 300.0);
        }
        assert!(session.marks().is_empty());
        assert!((session.view().visible.x - start.x - 20.0).abs() < 1e-9);
        // In mark mode, a left drag draws, but not with Space held.
        session.key(Key::Char('m'));
        session.send(Input::PointerDown {
            button: Button::Left,
            at: Point::new(400.0, 300.0),
            modifiers: space,
        });
        session.move_to(390.0, 300.0);
        session.up(Button::Left, 390.0, 300.0);
        assert!(session.marks().is_empty());
        assert!((session.view().visible.x - start.x - 30.0).abs() < 1e-9);
    }

    #[test]
    fn zoom_keys_and_pinch() {
        let mut session = three_images();
        session.key_with(Key::Plus, Modifiers::CTRL);
        assert_eq!(session.view().zoom, 0.5 * ZOOM_STEP);
        session.key_with(Key::Minus, Modifiers::CTRL);
        assert!(session.view().fit);
        // Without Ctrl, the zoom keys do nothing.
        for key in [Key::Plus, Key::Minus, Key::Char('0'), Key::Char('1')] {
            session.key(key);
            assert!(session.view().fit);
        }
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        assert_eq!(session.view().zoom, 1.0);
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        assert!(session.view().fit);
        session.send(Input::Pinch {
            at: Point::new(0.0, 0.0),
            scale: 2.0,
        });
        assert_eq!(session.view().zoom, 1.0);
        assert_eq!(session.view().visible.x, 0.0);
        // Nonsense factors are ignored.
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            session.send(Input::Pinch {
                at: Point::new(0.0, 0.0),
                scale,
            });
        }
        assert_eq!(session.view().zoom, 1.0);
        // Alt combinations and unbound keys do nothing.
        session.key_with(
            Key::Plus,
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        );
        session.key_with(Key::Char('q'), Modifiers::CTRL);
        session.key(Key::Char('q'));
        session.key(Key::Enter);
        assert_eq!(session.view().zoom, 1.0);
        // Far in, pixels are drawn as squares.
        session.send(Input::Wheel {
            at: Point::new(400.0, 300.0),
            delta: 20.0,
            horizontal: false,
            modifiers: Modifiers::CTRL,
        });
        assert!(session.app.scene().items.iter().any(|item| matches!(
            item,
            Item::Image {
                interpolation: Interpolation::Nearest,
                ..
            }
        )));
    }

    #[test]
    fn the_zoom_readout_fades_in_and_out() {
        let mut session = three_images();
        assert_eq!(session.readout(), None);
        let effects = session.key_with(Key::Char('0'), Modifiers::CTRL);
        assert!(effects.contains(&Effect::WakeAfter { ms: 16 }));
        assert_eq!(session.readout(), Some(("100%".to_string(), 0.0)));

        session.wait(500);
        let effects = session.send(Input::Tick);
        assert!(effects.contains(&Effect::Redraw));
        assert!(effects.contains(&Effect::WakeAfter { ms: 500 }));
        assert_eq!(session.readout(), Some(("100%".to_string(), 1.0)));
        // Nothing needs a wake-up sooner than the one pending.
        session.wait(100);
        let effects = session.send(Input::Theme { dark: false });
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::WakeAfter { .. }))
        );
        // A second zoom starts the readout again.
        let effects = session.key_with(Key::Plus, Modifiers::CTRL);
        assert!(effects.contains(&Effect::WakeAfter { ms: 16 }));
        assert_eq!(session.readout(), Some(("125%".to_string(), 0.0)));

        session.wait(1150);
        let effects = session.send(Input::Tick);
        assert!(effects.contains(&Effect::Redraw));
        assert!(effects.contains(&Effect::WakeAfter { ms: 16 }));
        let (_, alpha) = session.readout().unwrap();
        assert!((alpha - 0.5).abs() < 1e-3, "{alpha}");

        session.wait(200);
        let effects = session.send(Input::Tick);
        assert!(effects.contains(&Effect::Redraw));
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::WakeAfter { .. }))
        );
        assert_eq!(session.readout(), None);
        assert!(session.app.zoom_changed.is_none());

        // Zooming out from a fitted image does not show the readout again.
        session.key_with(Key::Char('b'), Modifiers::CTRL);
        let changed = session.app.zoom_changed;
        assert!(changed.is_some());
        session.wait(10);
        session.key_with(Key::Minus, Modifiers::CTRL);
        assert_eq!(session.app.zoom_changed, changed);
    }

    #[test]
    fn question_mark_and_f1_show_and_hide_the_shortcuts() {
        let mut session = three_images();
        let shown =
            |session: &Session| texts(&session.app.scene()).contains(&SHORTCUTS_TITLE.to_string());
        let selected = |session: &Session| session.app.set().selected();
        let first = selected(&session);
        assert!(!shown(&session));

        // `?` arrives with Shift on most layouts.
        let effects = session.key_with(Key::Char('?'), Modifiers::SHIFT);
        assert!(effects.contains(&Effect::Redraw));
        assert!(shown(&session));
        let scene = texts(&session.app.scene());
        for (keys, action) in SHORTCUTS {
            assert!(scene.contains(&keys.to_string()), "{keys}");
            assert!(scene.contains(&action.to_string()), "{action}");
        }
        session.key(Key::Char('?'));
        assert!(!shown(&session));
        session.key(Key::Function(1));
        assert!(shown(&session));
        session.key(Key::Function(1));
        assert!(!shown(&session));
        // Ctrl+F1 is not F1.
        session.key_with(Key::Function(1), Modifiers::CTRL);
        assert!(!shown(&session));

        // Escape only hides the list.
        session.key(Key::Char('m'));
        session.key(Key::Function(1));
        session.key(Key::Escape);
        assert!(!shown(&session));
        assert!(session.app.mark_mode());
        session.key(Key::Escape);
        assert!(!session.app.mark_mode());

        // Another key hides it and does its usual job.
        session.key(Key::Char('?'));
        session.key(Key::Right);
        assert!(!shown(&session));
        assert_ne!(selected(&session), first);

        // A click only hides it.
        session.key(Key::Char('?'));
        session.down(Button::Left, 400.0, 300.0);
        assert!(!shown(&session));
        assert_eq!(session.app.gesture, Gesture::Idle);
    }

    #[test]
    fn thumbnails_picked_in_the_strip_become_a_group_to_compare() {
        let mut session = Session::tall();
        session.open(&[
            r"C:\shots\one.png",
            r"C:\shots\two.png",
            r"C:\shots\three.png",
            r"C:\shots\four.png",
        ]);
        let click = |session: &mut Session, image: u32, modifiers: Modifiers| {
            let rect = session.cell(image);
            session.send(Input::PointerDown {
                button: Button::Left,
                at: Point::new(rect.x + 4.0, rect.y + 4.0),
                modifiers,
            });
            session.send(Input::PointerUp {
                button: Button::Left,
                at: Point::new(rect.x + 4.0, rect.y + 4.0),
            });
        };
        let groups = |session: &Session| {
            session
                .app
                .set()
                .iter()
                .map(|entry| (entry.id.0, entry.group.clone()))
                .collect::<Vec<_>>()
        };
        let group = |name: &str| Some(name.to_string());

        // C outside a group says how to make one.
        session.key(Key::Char('c'));
        assert!(session.app.compare.is_none());
        assert!(texts(&session.app.scene()).contains(&NOT_IN_A_GROUP.to_string()));

        // Shift picks from the shown image to the one clicked, and Ctrl
        // drops one; neither changes the shown image.
        click(&mut session, 3, Modifiers::SHIFT);
        assert_eq!(session.app.picked, [ImageId(1), ImageId(2), ImageId(3)]);
        click(&mut session, 2, Modifiers::CTRL);
        assert_eq!(session.app.picked, [ImageId(1), ImageId(3)]);
        assert_eq!(session.app.set().selected(), Some(ImageId(1)));

        session.key(Key::Char('g'));
        assert!(session.app.picked.is_empty());
        assert_eq!(
            groups(&session),
            [
                (1, group("Group 1")),
                (3, group("Group 1")),
                (2, None),
                (4, None)
            ]
        );
        session.key(Key::Char('c'));
        assert_eq!(session.app.compare.as_ref().unwrap().group, "Group 1");
        session.key(Key::Char('c'));

        // Ctrl picks one at a time, and a plain click drops the picks and
        // shows the image.
        click(&mut session, 4, Modifiers::CTRL);
        assert_eq!(session.app.picked, [ImageId(4)]);
        click(&mut session, 2, Modifiers::NONE);
        assert!(session.app.picked.is_empty());
        assert_eq!(session.app.set().selected(), Some(ImageId(2)));
        // So does Escape, before anything else it does.
        click(&mut session, 4, Modifiers::CTRL);
        session.key(Key::Char('m'));
        session.key(Key::Escape);
        assert!(session.app.picked.is_empty());
        assert!(session.app.mark_mode());
        session.key(Key::Escape);

        // With nothing picked, G puts the shown image in a group of its own.
        session.key(Key::Char('g'));
        assert_eq!(groups(&session)[2], (2, group("Group 2")));

        // A picked image that is closed is no longer picked.
        click(&mut session, 4, Modifiers::CTRL);
        let layout = session.app.strip_layout().unwrap();
        assert!(session.app.scene().items.iter().any(|item| matches!(
            item,
            Item::StrokeRect { rect, dashed: true, .. }
                if rect.x < layout.cells[3].rect.x
                    && rect.right() > layout.cells[3].rect.right()
        )));
        session.key(Key::Right);
        session.key(Key::Delete);
        assert!(session.app.picked.is_empty());
    }

    #[test]
    fn thumbnails_close_with_their_button() {
        let mut session = Session::tall();
        session.open(&[
            r"C:\shots\one.png",
            r"C:\shots\two.png",
            r"C:\shots\three.png",
            r"C:\shots\four.png",
        ]);
        let open = |session: &Session| -> Vec<u32> {
            session.app.set().iter().map(|entry| entry.id.0).collect()
        };
        let button = |session: &Session, image: u32| {
            let layout = session.app.strip_layout().expect("a strip");
            layout
                .close_button(ImageId(image))
                .expect("a button")
                .centre()
        };

        // The button shows only on the thumbnail under the pointer.
        assert!(session.app.close_button().is_none());
        let at = session.cell(2).centre();
        assert!(session.move_to(at.x, at.y).contains(&Effect::Redraw));
        assert!(matches!(session.app.close_button(), Some((_, false))));
        assert_eq!(lines(&session.app.scene()).len(), 2);
        let at = button(&session, 2);
        assert!(session.move_to(at.x, at.y).contains(&Effect::SetCursor {
            cursor: Cursor::Hand
        }));
        assert!(session.send(Input::PointerLeave).contains(&Effect::Redraw));
        assert!(lines(&session.app.scene()).is_empty());

        // Ctrl+click on the button picks the thumbnail, as elsewhere on it.
        session.send(Input::PointerDown {
            button: Button::Left,
            at,
            modifiers: Modifiers::CTRL,
        });
        assert_eq!(session.app.picked, [ImageId(2)]);

        // A click closes that image, and the shown one stays.
        session.down(Button::Left, at.x, at.y);
        session.up(Button::Left, at.x, at.y);
        assert_eq!(open(&session), [1, 3, 4]);
        assert_eq!(session.selected(), Some(1));

        // The shown one can be closed too, and the next is then shown.
        let at = button(&session, 1);
        session.down(Button::Left, at.x, at.y);
        session.up(Button::Left, at.x, at.y);
        assert_eq!(open(&session), [3, 4]);
        assert_eq!(session.selected(), Some(3));

        // While the list of shortcuts shows, a click only hides it.
        let at = button(&session, 4);
        session.move_to(at.x, at.y);
        session.key(Key::Char('?'));
        assert!(session.app.close_button().is_none());
        session.down(Button::Left, at.x, at.y);
        session.up(Button::Left, at.x, at.y);
        assert_eq!(open(&session), [3, 4]);
    }

    #[test]
    fn the_shortcuts_shrink_to_fit_a_small_window() {
        let mut session = three_images();
        let sizes = |session: &Session| {
            session
                .app
                .scene()
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Text {
                        text, rect, size, ..
                    } if text == "Pan" => Some((*rect, *size)),
                    _ => None,
                })
                .next()
        };
        session.key(Key::Char('?'));
        let (_, size) = sizes(&session).unwrap();
        assert_eq!(size, 14.0);

        session.send(Input::Resize {
            size: PixelSize::new(320, 240),
        });
        let (rect, size) = sizes(&session).unwrap();
        assert!(size < 14.0, "{size}");
        assert!(rect.right() <= 320.0 && rect.bottom() <= 240.0, "{rect:?}");
        let Some(Item::FillRect { rect: panel, .. }) = session
            .app
            .scene()
            .items
            .iter()
            .find(|item| matches!(item, Item::FillRect { colour, .. } if colour.a == 0.95))
            .cloned()
        else {
            panic!("no panel");
        };
        assert!(panel.x >= 16.0 && panel.y >= 16.0, "{panel:?}");
        assert!(
            panel.right() <= 304.0 && panel.bottom() <= 224.0,
            "{panel:?}"
        );
    }

    #[test]
    fn waiting_for_marks_until_ctrl_enter() {
        let mut session = three_images();
        let (waiter, effects) = session.request(Request::Marks {
            wait: true,
            timeout_ms: None,
            clear: true,
        });
        assert!(reply(&effects, waiter).is_none());
        assert!(session.app.waiting());
        assert_eq!(
            title(&effects),
            Some(
                "Agent waiting for your marks (Ctrl+Enter when done) — one.png — 1600 × 1200 — Seer"
            )
        );
        assert!(texts(&session.app.scene()).contains(&WAITING_TITLE.to_string()));
        // A second waiter that goes away is forgotten.
        let (gone, _) = session.request(Request::Marks {
            wait: true,
            timeout_ms: None,
            clear: false,
        });
        session.send(Input::Disconnected { id: gone });

        session.mark((100.0, 100.0), (300.0, 200.0), "here");
        // Ctrl+Enter in the note field keeps the note and finishes.
        session.drag(Button::Right, (400.0, 300.0), (500.0, 400.0));
        session.send(Input::NoteText {
            text: "and here".into(),
        });
        let effects = session.key_with(Key::Enter, Modifiers::CTRL);
        let Some(Ok(Reply::Marks { marks })) = reply(&effects, waiter) else {
            panic!("{effects:?}");
        };
        assert_eq!(marks.len(), 2);
        assert!(reply(&effects, gone).is_none());
        assert!(!session.app.waiting());
        assert_eq!(title(&effects), Some("one.png — 1600 × 1200 — Seer"));
        // The waiter asked for the marks to be cleared.
        assert!(session.marks().is_empty());
        // Ctrl+Enter with nobody waiting does nothing.
        assert!(session.key_with(Key::Enter, Modifiers::CTRL).is_empty());
    }

    #[test]
    fn the_banner_done_button_finishes_marking() {
        let mut session = three_images();
        let (waiter, _) = session.request(Request::Marks {
            wait: true,
            timeout_ms: Some(60_000),
            clear: false,
        });
        session.mark((100.0, 100.0), (300.0, 200.0), "kept");
        // The banner swallows clicks, and the button shows a hand.
        session.down(Button::Left, 100.0, 20.0);
        assert_eq!(session.app.gesture, Gesture::Idle);
        let effects = session.move_to(760.0, 20.0);
        assert!(effects.contains(&Effect::SetCursor {
            cursor: Cursor::Hand
        }));
        let effects = session.down(Button::Left, 760.0, 20.0);
        assert!(matches!(
            reply(&effects, waiter),
            Some(Ok(Reply::Marks { .. }))
        ));
        assert_eq!(session.marks().len(), 1);
    }

    #[test]
    fn waiting_for_marks_times_out() {
        let mut session = three_images();
        let (waiter, effects) = session.request(Request::Marks {
            wait: true,
            timeout_ms: Some(5_000),
            clear: false,
        });
        assert!(effects.contains(&Effect::WakeAfter { ms: 5_000 }));
        session.wait(4_000);
        assert!(reply(&session.send(Input::Tick), waiter).is_none());
        session.wait(1_000);
        let effects = session.send(Input::Tick);
        let Some(Err(error)) = reply(&effects, waiter) else {
            panic!("{effects:?}");
        };
        assert_eq!(error.code, ErrorCode::Timeout);
        assert_eq!(error.message, "marking was not finished within 5 seconds");
        assert!(!session.app.waiting());
    }

    #[test]
    fn marks_can_be_read_and_cleared_without_waiting() {
        let mut session = three_images();
        // Marks are reported in the order of their images in the set.
        session.key(Key::Right);
        session.mark((300.0, 200.0), (400.0, 300.0), "two");
        session.key(Key::Left);
        session.mark((100.0, 100.0), (300.0, 200.0), "one");
        let notes: Vec<String> = session.marks().into_iter().map(|mark| mark.note).collect();
        assert_eq!(notes, ["one", "two"]);
        let reply = session.ask(Request::Marks {
            wait: false,
            timeout_ms: None,
            clear: true,
        });
        let Ok(Reply::Marks { marks }) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(marks.len(), 2);
        assert!(session.marks().is_empty());
    }

    #[test]
    fn quitting_answers_waiters() {
        let mut session = three_images();
        let (waiter, _) = session.request(Request::Marks {
            wait: true,
            timeout_ms: None,
            clear: false,
        });
        let (quit, effects) = session.request(Request::Quit);
        assert_eq!(reply(&effects, quit), Some(Ok(Reply::Done)));
        assert!(matches!(
            reply(&effects, waiter),
            Some(Ok(Reply::Marks { .. }))
        ));
        assert!(effects.contains(&Effect::Quit));
    }

    #[test]
    fn compare_tiles_a_group_with_one_shared_view() {
        let mut session = Session::tall();
        session.open(&[r"C:\solo.png"]);
        session.open_with(&[r"C:\before.png", r"C:\after.png"], Some("fix"), false);
        session.decode(1, 800, 600);
        session.decode(2, 1600, 1200);
        session.decode(3, 1600, 1200);
        assert_eq!(session.selected(), Some(2));
        let effects = session.key(Key::Char('c'));
        assert_eq!(title(&effects), Some("fix — compare — Seer"));
        assert_eq!(session.list().compare, Some(CompareLayout::Tiles));
        let scene = session.app.scene();
        assert_eq!(
            images(&scene),
            [
                (2, Rect::new(4.0, 4.0, 392.0, 564.0)),
                (3, Rect::new(404.0, 4.0, 392.0, 564.0))
            ]
        );
        assert!(texts(&scene).contains(&"after.png".to_string()));
        assert!(strokes(&scene).contains(&(Rect::new(4.0, 4.0, 392.0, 592.0), false)));

        // Zooming either tile zooms both.
        session.send(Input::Wheel {
            at: Point::new(600.0, 300.0),
            delta: 3.0,
            horizontal: false,
            modifiers: Modifiers::CTRL,
        });
        let view = session.view();
        assert!(!view.fit);
        let transforms: Vec<f64> = session
            .app
            .scene()
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Image { transform, .. } => Some(transform.m11),
                _ => None,
            })
            .collect();
        assert_eq!(transforms, [view.zoom, view.zoom]);

        // Moving within the group keeps compare view; leaving it ends it.
        session.key(Key::Right);
        assert_eq!(session.list().compare, Some(CompareLayout::Tiles));
        session.key(Key::Home);
        assert_eq!(session.list().compare, None);
        // C on an image with no group does nothing.
        session.key(Key::Char('c'));
        assert_eq!(session.list().compare, None);
        // Leaving compare view with C keeps the shared view.
        session.key(Key::End);
        session.key(Key::Char('c'));
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        session.key(Key::Char('c'));
        assert_eq!(session.list().compare, None);
        assert_eq!(session.view().zoom, 1.0);
    }

    #[test]
    fn compare_tiles_four_up_in_a_grid() {
        let mut session = Session::tall();
        let paths = [r"C:\1.png", r"C:\2.png", r"C:\3.png", r"C:\4.png"];
        session.open_with(&paths, Some("many"), true);
        let effects = session.decode(1, 10, 10);
        assert!(effects.contains(&Effect::Redraw));
        assert_eq!(session.list().compare, Some(CompareLayout::Tiles));
        let panes = session.app.panes();
        let corners: Vec<(f64, f64)> = panes
            .iter()
            .map(|pane| (pane.viewport.x, pane.viewport.y))
            .collect();
        assert_eq!(
            corners,
            [(4.0, 4.0), (404.0, 4.0), (4.0, 304.0), (404.0, 304.0)]
        );
        // Clicking a tile selects its image; dragging one pans them all and
        // leaves the selection alone.
        session.down(Button::Left, 600.0, 400.0);
        session.up(Button::Left, 600.0, 400.0);
        assert_eq!(session.selected(), Some(4));
        assert_eq!(session.list().compare, Some(CompareLayout::Tiles));
        session.drag(Button::Left, (200.0, 100.0), (220.0, 100.0));
        assert_eq!(session.selected(), Some(4));
        // In the split view a click selects nothing, since the selected
        // image is always the left one.
        session.key(Key::Char('s'));
        session.down(Button::Left, 700.0, 300.0);
        session.up(Button::Left, 700.0, 300.0);
        assert_eq!(session.selected(), Some(4));
        session.key(Key::Char('s'));
        // Opening more of the group with --compare keeps compare view, and
        // five tiles take three columns.
        session.open_with(&[r"C:\5.png"], Some("many"), true);
        assert_eq!(session.list().compare, Some(CompareLayout::Tiles));
        let columns: Vec<f64> = session
            .app
            .panes()
            .iter()
            .map(|pane| pane.viewport.x.round())
            .collect();
        assert_eq!(columns, [4.0, 271.0, 537.0, 4.0, 271.0]);
    }

    #[test]
    fn compare_split_divides_two_images_with_a_draggable_line() {
        let mut session = Session::tall();
        session.request(open_request(
            &[r"C:\before.png", r"C:\after.png"],
            Some("fix"),
            &["before", "after"],
            true,
            None,
        ));
        session.decode(1, 800, 600);
        session.decode(2, 800, 600);
        // S does nothing outside compare view, so open it first.
        session.key(Key::Char('s'));
        assert_eq!(session.list().compare, Some(CompareLayout::Split));
        let scene = session.app.scene();
        assert_eq!(
            images(&scene),
            [
                (1, Rect::new(0.0, 0.0, 400.0, 600.0)),
                (2, Rect::new(400.0, 0.0, 400.0, 600.0))
            ]
        );
        assert!(texts(&scene).contains(&"before".to_string()));
        assert!(
            scene
                .items
                .iter()
                .any(|item| matches!(item, Item::Line { .. }))
        );

        // Hovering over the divider shows the resize cursor; dragging moves it.
        let effects = session.move_to(402.0, 300.0);
        assert!(effects.contains(&Effect::SetCursor {
            cursor: Cursor::SizeWestEast
        }));
        session.drag(Button::Left, (402.0, 300.0), (600.0, 300.0));
        assert_eq!(
            images(&session.app.scene())[0],
            (1, Rect::new(0.0, 0.0, 600.0, 600.0))
        );
        session.drag(Button::Left, (600.0, 300.0), (-100.0, 300.0));
        assert_eq!(images(&session.app.scene())[0].1.width, 40.0);

        // A mark drawn on the right side belongs to the right image.
        session.mark((500.0, 100.0), (600.0, 200.0), "right");
        assert_eq!(session.marks()[0].image, ImageId(2));
        // A mark that crosses the divider is cut off there, not closed along
        // it: its left edge is hidden, and nothing is drawn at the divider
        // but the divider itself.
        session.mark((60.0, 300.0), (20.0, 350.0), "across");
        assert_eq!(session.marks()[1].rect, PixelRect::new(20, 300, 40, 50));
        let marks: Vec<(Point, Point)> = session
            .app
            .scene()
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Line {
                    from, to, colour, ..
                } if *colour == MARK && from.y >= 300.0 => Some((*from, *to)),
                _ => None,
            })
            .collect();
        assert_eq!(
            marks,
            [
                (Point::new(40.0, 300.0), Point::new(61.0, 300.0)),
                (Point::new(40.0, 350.0), Point::new(61.0, 350.0)),
                (Point::new(60.0, 300.0), Point::new(60.0, 350.0)),
            ]
        );

        // The second image's partner wraps round to the first.
        session.key(Key::Right);
        assert_eq!(images(&session.app.scene())[1].0, 1);

        // Leaving the split while dragging the divider ends the drag.
        session.down(Button::Left, 40.0, 300.0);
        session.key(Key::Char('s'));
        assert_eq!(session.app.gesture, Gesture::Idle);
        assert_eq!(session.list().compare, Some(CompareLayout::Tiles));
    }

    #[test]
    fn debug_input_needs_headless() {
        let mut session = three_images();
        let events = vec![
            Input::Key {
                key: Key::Right,
                modifiers: Modifiers::NONE,
            },
            Input::Key {
                key: Key::Delete,
                modifiers: Modifiers::NONE,
            },
            Input::PointerDown {
                button: Button::Right,
                at: Point::new(100.0, 100.0),
                modifiers: Modifiers::NONE,
            },
            Input::PointerUp {
                button: Button::Right,
                at: Point::new(300.0, 200.0),
            },
            Input::NoteText {
                text: "typed".into(),
            },
            Input::Key {
                key: Key::Enter,
                modifiers: Modifiers::NONE,
            },
        ];
        let reply = session.ask(Request::DebugInput {
            events: events.clone(),
        });
        assert_eq!(reply, Ok(Reply::Done));
        assert_eq!(session.selected(), Some(3));
        assert_eq!(session.marks()[0].note, "typed");

        let mut session = Session::with(Config {
            headless: false,
            size: WINDOW,
            dpi: 96,
            dark: true,
        });
        let error = session.ask(Request::DebugInput { events }).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotHeadless);
    }

    #[test]
    fn screenshots_and_timings_go_to_the_window() {
        let mut session = Session::new();
        let (id, effects) = session.request(Request::Screenshot {
            path: r"C:\out.png".into(),
        });
        assert!(effects.contains(&Effect::Screenshot {
            id,
            path: r"C:\out.png".into()
        }));
        let (id, effects) = session.request(Request::DebugTimings);
        assert!(effects.contains(&Effect::ReportTimings { id }));
    }

    /// The images whose thumbnails `effects` ask for, at the strip's size at
    /// 100% scale.
    fn thumbnails_asked(effects: &[Effect]) -> Vec<u32> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Decode {
                    image,
                    target: DecodeTarget::Thumbnail { at_most },
                    ..
                } => {
                    assert_eq!(*at_most, PixelSize::new(64, 48));
                    Some(image.0)
                }
                _ => None,
            })
            .collect()
    }

    fn thumbnails_drawn(scene: &Scene) -> Vec<(u32, Rect)> {
        scene
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Thumbnail { image, rect } => Some((image.0, *rect)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_strip_shows_thumbnails_of_two_or_more_images() {
        let mut session = Session::new();
        let (_, effects) = session.open_with(&[r"C:\one.png"], None, false);
        assert!(thumbnails_asked(&effects).is_empty());
        session.decode(1, 800, 600);
        assert_eq!(
            images(&session.app.scene()),
            [(1, Rect::new(0.0, 0.0, 800.0, 600.0))]
        );

        // A second image brings the strip, and asks for both thumbnails.
        let (_, effects) = session.open_with(&[r"C:\two.png"], Some("pair"), false);
        assert_eq!(thumbnails_asked(&effects), [1, 2]);
        session.key(Key::Left);
        let scene = session.app.scene();
        assert_eq!(images(&scene), [(1, Rect::new(0.0, 0.0, 800.0, 516.0))]);
        assert!(thumbnails_drawn(&scene).is_empty());
        assert!(texts(&scene).contains(&"pair".to_string()));
        // The selected thumbnail's box is outlined.
        assert!(
            strokes(&scene).contains(&(Rect::new(6.0, 538.0, 68.0, 52.0), false)),
            "{:?}",
            strokes(&scene)
        );

        // A decoded thumbnail is drawn fitted in its box, and the shown image
        // is unaffected.
        let effects = session.send(Input::Decoded {
            image: ImageId(2),
            target: DecodeTarget::Thumbnail {
                at_most: PixelSize::new(64, 48),
            },
            size: PixelSize::new(1000, 250),
        });
        assert!(effects.contains(&Effect::Redraw));
        assert_eq!(
            thumbnails_drawn(&session.app.scene()),
            [(2, Rect::new(84.0, 556.0, 64.0, 16.0))]
        );
        assert_eq!(session.list().images[1].size, None);

        // A thumbnail is asked for once, and again when its file changes.
        assert!(thumbnails_asked(&session.key(Key::Right)).is_empty());
        assert_eq!(session.selected(), Some(2));
        let effects = session.send(Input::FileChanged { image: ImageId(2) });
        assert_eq!(thumbnails_asked(&effects), [2]);

        // Closing down to one image hides the strip.
        session.key_with(Key::Char('w'), Modifiers::CTRL);
        let scene = session.app.scene();
        assert!(thumbnails_drawn(&scene).is_empty());
        assert_eq!(images(&scene), [(1, Rect::new(0.0, 0.0, 800.0, 600.0))]);
    }

    #[test]
    fn the_strip_follows_the_selection_scrolls_and_selects_on_a_click() {
        let mut session = Session::new();
        let paths: Vec<String> = (1..=30).map(|n| format!(r"C:\{n}.png")).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let (_, effects) = session.open_with(&paths, None, false);
        // 800 pixels show eleven thumbnails of 64 with gaps of 8.
        let first: Vec<u32> = (1..=11).collect();
        assert_eq!(thumbnails_asked(&effects), first);

        // Going to the end scrolls the strip there, and asks for what it
        // brings into view.
        let effects = session.key(Key::End);
        let last: Vec<u32> = (20..=30).collect();
        assert_eq!(thumbnails_asked(&effects), last);

        // Clicking a thumbnail selects its image.
        let layout = session.app.strip_layout().unwrap();
        let cell = layout.cells[24].rect;
        session.down(Button::Left, cell.x + 1.0, cell.y + 1.0);
        session.up(Button::Left, cell.x + 1.0, cell.y + 1.0);
        assert_eq!(session.selected(), Some(25));
        assert_eq!(session.app.strip_layout(), Some(layout));
        session.decode(25, 800, 600);

        // The wheel over the strip scrolls it rather than zooming.
        let zoom = session.view().zoom;
        let effects = session.send(Input::Wheel {
            at: Point::new(400.0, 560.0),
            delta: 3.0,
            horizontal: false,
            modifiers: Modifiers::CTRL,
        });
        assert_eq!(thumbnails_asked(&effects), [17, 18, 19]);
        assert_eq!(session.view().zoom, zoom);
        // A click between thumbnails does nothing.
        let layout = session.app.strip_layout().unwrap();
        let gap = layout.cells[20].rect.right() + 4.0;
        session.down(Button::Left, gap, 560.0);
        session.up(Button::Left, gap, 560.0);
        assert_eq!(session.selected(), Some(25));

        // Dragging the strip scrolls it with the pointer, from a thumbnail or
        // a gap, without selecting anything.
        let start = |session: &Session| session.app.strip_layout().unwrap().cells[0].rect.x;
        let before = start(&session);
        let cell = layout.cells[20].rect;
        session.drag(Button::Left, (cell.x + 1.0, 560.0), (cell.x + 101.0, 560.0));
        assert_eq!(start(&session), before + 100.0);
        assert_eq!(session.selected(), Some(25));
        session.down(Button::Left, gap, 560.0);
        session.move_to(gap - 50.0, 560.0);
        assert_eq!(session.app.cursor(), Cursor::Move);
        session.up(Button::Left, gap - 50.0, 560.0);
        assert_eq!(start(&session), before + 50.0);
        // A press that moves less than a drag still selects.
        let cell = session.app.strip_layout().unwrap().cells[20].rect;
        session.down(Button::Left, cell.x + 1.0, 560.0);
        session.move_to(cell.x + 2.0, 560.0);
        session.up(Button::Left, cell.x + 2.0, 560.0);
        assert_eq!(start(&session), before + 50.0);
        assert_eq!(session.selected(), Some(21));
    }

    #[test]
    fn window_changes_redraw() {
        let mut session = three_images();
        assert!(
            session
                .send(Input::Theme { dark: false })
                .contains(&Effect::Redraw)
        );
        assert_eq!(session.app.scene().background, LIGHT.background);
        // The strip grows with the scale.
        assert!(
            session
                .send(Input::Dpi { dpi: 192 })
                .contains(&Effect::Redraw)
        );
        session.mark((100.0, 100.0), (300.0, 200.0), "scaled");
        let effects = session.send(Input::Resize {
            size: PixelSize::new(1600, 1200 + 168),
        });
        assert!(effects.contains(&Effect::Redraw));
        assert_eq!(session.view().zoom, 1.0);
        assert_eq!(session.app.scene().size, PixelSize::new(1600, 1368));
        // Earlier times than the last are treated as the last.
        let earlier = session.now - Duration::from_secs(1);
        session.app.handle(Input::Tick, earlier);
        assert_eq!(session.app.now, session.now);
    }

    /// The copies asked for: each one's image, size, region and rotation.
    fn copies(effects: &[Effect]) -> Vec<(u32, PixelSize, PixelRect, Rotation)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Copy {
                    image,
                    size,
                    region,
                    rotation,
                } => Some((image.0, *size, *region, *rotation)),
                _ => None,
            })
            .collect()
    }

    fn copy(session: &mut Session) -> Vec<(u32, PixelSize, PixelRect, Rotation)> {
        copies(&session.key_with(Key::Char('c'), Modifiers::CTRL))
    }

    #[test]
    fn ctrl_c_copies_the_shown_image_as_turned() {
        let mut session = Session::new();
        // Nothing to copy.
        assert!(copy(&mut session).is_empty());
        session.open(&[r"C:\shots\one.png"]);
        session.decode(1, 1600, 1200);
        let size = PixelSize::new(1600, 1200);
        let whole = PixelRect::whole(size);
        assert_eq!(copy(&mut session), [(1, size, whole, Rotation::None)]);
        // Each copy is sent once.
        assert!(copies(&session.send(Input::Tick)).is_empty());
        session.key(Key::Char('r'));
        assert_eq!(
            copy(&mut session),
            [(1, size, whole, Rotation::Clockwise90)]
        );

        // The window reports the result in the readout, in place of the zoom.
        let effects = session.send(Input::Copied {
            size: PixelSize::new(1200, 1600),
        });
        assert!(effects.contains(&Effect::Redraw));
        assert!(effects.contains(&Effect::WakeAfter { ms: 16 }));
        assert_eq!(
            session.readout_text().as_deref(),
            Some("Copied 1200 × 1600")
        );
        session.wait(1300);
        session.send(Input::Tick);
        assert_eq!(session.readout_text(), None);
        assert!(session.app.notice.is_none());

        session.send(Input::CopyFailed);
        assert_eq!(session.readout_text().as_deref(), Some(COPY_FAILED));
        // A zoom replaces the notice, and a notice the zoom.
        session.key_with(Key::Char('0'), Modifiers::CTRL);
        assert_eq!(session.readout_text().as_deref(), Some("100%"));
        session.send(Input::Copied { size });
        assert_eq!(
            session.readout_text().as_deref(),
            Some("Copied 1600 × 1200")
        );
        assert!(session.app.zoom_changed.is_none());
    }

    #[test]
    fn ctrl_c_copies_the_selected_mark() {
        let mut session = Session::new();
        session.open(&[r"C:\shots\one.png"]);
        session.decode(1, 1600, 1200);
        // At this zoom of 50%, the mark covers (200, 200) to (600, 400).
        session.mark((100.0, 100.0), (300.0, 200.0), "here");
        session.down(Button::Left, 200.0, 150.0);
        session.up(Button::Left, 200.0, 150.0);
        let size = PixelSize::new(1600, 1200);
        assert_eq!(
            copy(&mut session),
            [(1, size, PixelRect::new(200, 200, 400, 200), Rotation::None)]
        );
        // With no mark selected, the whole image is copied.
        session.key(Key::Escape);
        assert_eq!(
            copy(&mut session),
            [(1, size, PixelRect::whole(size), Rotation::None)]
        );

        // A mark left partly outside the image by a smaller reload is cut to
        // the image; one left wholly outside copies nothing.
        session.down(Button::Left, 200.0, 150.0);
        session.up(Button::Left, 200.0, 150.0);
        session.send(Input::FileChanged { image: ImageId(1) });
        session.decode(1, 400, 300);
        assert_eq!(
            copy(&mut session),
            [(
                1,
                PixelSize::new(400, 300),
                PixelRect::new(200, 200, 200, 100),
                Rotation::None
            )]
        );
        session.send(Input::FileChanged { image: ImageId(1) });
        session.decode(1, 100, 100);
        assert!(copy(&mut session).is_empty());
        assert_eq!(session.readout_text().as_deref(), Some(COPY_FAILED));
    }

    #[test]
    fn a_copy_waits_for_the_full_decode() {
        let mut session = Session::new();
        session.open(&[r"C:\shots\one.png", r"C:\shots\two.png"]);
        session.send(Input::Decoded {
            image: ImageId(1),
            target: DecodeTarget::Fit { within: WINDOW },
            size: PixelSize::new(4000, 3000),
        });
        assert_eq!(session.list().images[0].state, LoadState::Preview);
        assert!(copy(&mut session).is_empty());
        let effects = session.decode(1, 4000, 3000);
        let size = PixelSize::new(4000, 3000);
        assert_eq!(
            copies(&effects),
            [(1, size, PixelRect::whole(size), Rotation::None)]
        );
        assert!(copies(&session.decode(1, 4000, 3000)).is_empty());

        // Moving to another image drops a copy still waiting.
        session.send(Input::FileChanged { image: ImageId(1) });
        assert!(copy(&mut session).is_empty());
        session.key(Key::Right);
        session.key(Key::Left);
        assert!(copies(&session.decode(1, 4000, 3000)).is_empty());

        // So does a decode that fails.
        session.send(Input::FileChanged { image: ImageId(1) });
        assert!(copy(&mut session).is_empty());
        session.send(Input::DecodeFailed {
            image: ImageId(1),
            error: Error::new(ErrorCode::DecodeFailed, "broken"),
        });
        assert!(session.app.copy.is_none());

        // And closing the image.
        session.key(Key::Right);
        assert!(copy(&mut session).is_empty());
        assert!(session.app.copy.is_some());
        session.key_with(Key::Char('w'), Modifiers::CTRL);
        assert!(session.app.copy.is_none());
    }

    #[test]
    fn in_compare_view_ctrl_c_copies_the_selected_image() {
        let mut session = Session::tall();
        session.open_with(&[r"C:\before.png", r"C:\after.png"], Some("fix"), true);
        session.decode(1, 1600, 1200);
        session.decode(2, 800, 600);
        session.key(Key::Right);
        session.key(Key::Char('r'));
        let size = PixelSize::new(800, 600);
        let expected = [(2, size, PixelRect::whole(size), Rotation::Clockwise90)];
        assert_eq!(copy(&mut session), expected);
        session.key(Key::Char('s'));
        assert_eq!(copy(&mut session), expected);
    }

    #[test]
    fn ctrl_c_in_the_note_field_is_left_to_the_field() {
        let mut session = Session::new();
        session.open(&[r"C:\shots\one.png"]);
        session.decode(1, 1600, 1200);
        session.drag(Button::Right, (100.0, 100.0), (300.0, 200.0));
        assert!(copy(&mut session).is_empty());
        assert!(session.app.copy.is_none());
    }

    /// The pastes asked for.
    fn pastes(effects: &[Effect]) -> Vec<Paste> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Paste { paste } => Some(paste.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ctrl_v_opens_what_the_window_pasted() {
        let mut session = Session::new();
        session.open(&[r"C:\shots\one.png"]);
        let asked = pastes(&session.key_with(Key::Char('v'), Modifiers::CTRL));
        let paste = Paste {
            reply: None,
            group: None,
            caption: None,
            activate: true,
        };
        assert_eq!(asked, std::slice::from_ref(&paste));
        // A plain V pastes nothing.
        assert!(pastes(&session.key(Key::Char('v'))).is_empty());

        let effects = session.send(Input::Pasted {
            paste: paste.clone(),
            files: vec![PathBuf::from(r"C:\pasted\pasted-1.png")],
            failed: Vec::new(),
        });
        assert!(effects.contains(&Effect::Activate));
        assert!(!effects.iter().any(|e| matches!(e, Effect::Reply { .. })));
        let list = session.list();
        assert_eq!(list.images.len(), 2);
        assert_eq!(
            list.images[1].path,
            PathBuf::from(r"C:\pasted\pasted-1.png")
        );
        assert_eq!(list.selected, Some(ImageId(2)));
        assert_eq!(session.readout_text(), None);

        // Files copied in Explorer open as they are; one that is gone says
        // the paste failed.
        session.send(Input::Pasted {
            paste: paste.clone(),
            files: vec![PathBuf::from(r"C:\shots\missing.png")],
            failed: Vec::new(),
        });
        assert_eq!(session.readout_text().as_deref(), Some(PASTE_FAILED));
        assert_eq!(session.list().images.len(), 2);
    }

    #[test]
    fn a_failed_paste_says_why_even_with_nothing_open() {
        let mut session = Session::new();
        let paste = pastes(&session.key_with(Key::Char('v'), Modifiers::CTRL))
            .pop()
            .unwrap();
        let effects = session.send(Input::PasteFailed {
            paste: paste.clone(),
            error: Error::new(ErrorCode::NoImages, "the clipboard holds no image"),
        });
        assert!(effects.contains(&Effect::Redraw));
        assert_eq!(session.readout_text().as_deref(), Some(NOTHING_TO_PASTE));
        session.wait(1300);
        session.send(Input::Tick);
        assert_eq!(session.readout_text(), None);

        session.send(Input::PasteFailed {
            paste,
            error: Error::unexpected("the clipboard is busy"),
        });
        assert_eq!(session.readout_text().as_deref(), Some(PASTE_FAILED));
    }

    #[test]
    fn seer_paste_is_answered_once_the_window_has_pasted() {
        let mut session = Session::new();
        let (id, effects) = session.request(Request::Paste {
            group: Some("bugs".into()),
            caption: Some("menu".into()),
            activate: false,
        });
        assert!(reply(&effects, id).is_none());
        let paste = Paste {
            reply: Some(id),
            group: Some("bugs".into()),
            caption: Some("menu".into()),
            activate: false,
        };
        assert_eq!(pastes(&effects), std::slice::from_ref(&paste));

        // Files that could not be copied are reported with the opened ones.
        let uncopied = OpenFailure {
            path: PathBuf::from(r"C:\notes.txt"),
            error: Error::new(ErrorCode::UnsupportedFormat, "not an image"),
        };
        let effects = session.send(Input::Pasted {
            paste: paste.clone(),
            files: vec![PathBuf::from(r"C:\pasted\pasted-1.png")],
            failed: vec![uncopied.clone()],
        });
        assert!(effects.contains(&Effect::FlashTaskbar));
        match reply(&effects, id) {
            Some(Ok(Reply::Opened(opened))) => {
                assert_eq!(opened.images.len(), 1);
                assert_eq!(opened.images[0].id, ImageId(1));
                assert_eq!(opened.failed, [uncopied]);
            }
            other => panic!("{other:?}"),
        }
        let list = session.list();
        assert_eq!(list.images[0].group.as_deref(), Some("bugs"));
        assert_eq!(list.images[0].caption.as_deref(), Some("menu"));

        let error = Error::new(ErrorCode::NoImages, "the clipboard holds no image");
        let effects = session.send(Input::PasteFailed {
            paste,
            error: error.clone(),
        });
        assert_eq!(reply(&effects, id), Some(Err(error)));
    }

    /// The files closing asked to have deleted.
    fn discards(effects: &[Effect]) -> Vec<PathBuf> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Discard { path } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn closing_a_pasted_image_deletes_its_file() {
        let mut session = Session::new();
        session.open(&[r"C:\shots\one.png"]);
        let pasted: Vec<PathBuf> = (1..=4)
            .map(|n| PathBuf::from(format!(r"C:\pasted\{n}.png")))
            .collect();
        session.send(Input::Pasted {
            paste: Paste {
                reply: None,
                group: Some("g".into()),
                caption: None,
                activate: true,
            },
            files: pasted.clone(),
            failed: Vec::new(),
        });
        assert_eq!(session.list().images.len(), 5);

        // Opening a pasted file again selects it, and it is still deleted
        // once closed.
        session.open(&[r"C:\pasted\1.png"]);
        assert_eq!(discards(&session.key(Key::Delete)), [pasted[0].clone()]);
        session.open(&[r"C:\pasted\2.png"]);
        let closed = discards(&session.key_with(Key::Char('w'), Modifiers::CTRL));
        assert_eq!(closed, [pasted[1].clone()]);
        let (_, effects) = session.request(Request::Close {
            images: vec![ImageRef::Path(pasted[2].clone()), ImageRef::Id(ImageId(1))],
        });
        assert_eq!(discards(&effects), [pasted[2].clone()]);
        let (_, effects) = session.request(Request::Clear { group: "g".into() });
        assert_eq!(discards(&effects), [pasted[3].clone()]);

        session.open(&[r"C:\shots\one.png"]);
        let (_, effects) = session.request(Request::CloseAll);
        assert!(
            discards(&effects).is_empty(),
            "opened files are never deleted"
        );
    }
}
