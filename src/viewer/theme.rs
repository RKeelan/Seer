//! Following the system's light or dark setting for apps, including the
//! window's frame.
//!
//! The setting is the `AppsUseLightTheme` value under the user's
//! `Personalize` key, read once before the first frame (it is the only
//! registry read start-up makes) and again whenever Windows broadcasts
//! `WM_SETTINGCHANGE` with `ImmersiveColorSet`, which it does when the
//! setting changes.

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
};
use windows::Win32::System::Registry::REG_DWORD;
use windows::core::{BOOL, PCWSTR};

use super::note::colorref;
use crate::model::app::frame_colours;
use crate::registry::{Key, Value};

/// Where Windows keeps the light or dark setting, under `HKEY_CURRENT_USER`.
pub const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// The `lParam` string of the `WM_SETTINGCHANGE` that announces a change to
/// the light or dark setting.
const IMMERSIVE_COLOR_SET: &str = "ImmersiveColorSet";

/// Whether apps should be dark, per the user's setting. Windows treats a
/// missing setting as light.
pub fn apps_dark() -> bool {
    apps_dark_in(PERSONALIZE)
}

/// Whether apps should be dark, per the `AppsUseLightTheme` value under
/// `key`, a path under `HKEY_CURRENT_USER`.
pub fn apps_dark_in(key: &str) -> bool {
    let light = Key::open(key, false)
        .ok()
        .flatten()
        .and_then(|key| key.get("AppsUseLightTheme").ok().flatten());
    matches!(light, Some(Value::Other(kind, data)) if kind == REG_DWORD.0 && data == 0u32.to_le_bytes())
}

/// Gives the window's frame the dark or light theme's colours, as the
/// window is active or in the background (see [`frame_colours`]). Windows
/// draws the title bar and border in them, never in the accent colour, and
/// the caption buttons dark or light to suit.
pub fn set_frame(hwnd: HWND, dark: bool, active: bool) {
    set_attribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, BOOL::from(dark));
    let colours = frame_colours(dark, active);
    set_attribute(hwnd, DWMWA_CAPTION_COLOR, colorref(colours.caption));
    set_attribute(hwnd, DWMWA_TEXT_COLOR, colorref(colours.text));
    set_attribute(hwnd, DWMWA_BORDER_COLOR, colorref(colours.border));
}

/// Sets one of the window's DWM attributes. Failure, as on Windows versions
/// without the attribute (the colours need Windows 11), leaves the default.
fn set_attribute<T: Copy>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: T) {
    // SAFETY: the attribute's data is a live local of the size given, and
    // each caller passes the type the attribute takes: a BOOL or a COLORREF.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute,
            (&raw const value).cast(),
            size_of::<T>() as u32,
        )
    };
}

/// Whether a `WM_SETTINGCHANGE` with this `lParam` announces a change to the
/// light or dark setting.
pub fn is_theme_change(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return false;
    }
    // SAFETY: a non-zero lParam of WM_SETTINGCHANGE points to a
    // null-terminated string naming the changed area, valid for the call.
    let name = unsafe { PCWSTR(lparam.0 as *const u16).to_string() };
    name.is_ok_and(|name| name == IMMERSIVE_COLOR_SET)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::HSTRING;

    use crate::registry::TestRoot;

    #[test]
    fn the_setting_is_read_from_the_personalize_key() {
        let root = TestRoot::new().unwrap();
        let key = Key::create(root.path()).unwrap();
        // Missing means light.
        assert!(!apps_dark_in(root.path()));
        key.set(
            "AppsUseLightTheme",
            &Value::Other(4, 0u32.to_le_bytes().to_vec()),
        )
        .unwrap();
        assert!(apps_dark_in(root.path()));
        key.set(
            "AppsUseLightTheme",
            &Value::Other(4, 1u32.to_le_bytes().to_vec()),
        )
        .unwrap();
        assert!(!apps_dark_in(root.path()));
        // A value of the wrong type is ignored.
        key.set("AppsUseLightTheme", &Value::String("0".into()))
            .unwrap();
        assert!(!apps_dark_in(root.path()));
        // The real setting can be read, whatever it is.
        let _ = apps_dark();
    }

    #[test]
    fn only_the_colour_set_change_is_a_theme_change() {
        let colour = HSTRING::from("ImmersiveColorSet");
        let other = HSTRING::from("Environment");
        assert!(is_theme_change(LPARAM(colour.as_ptr() as isize)));
        assert!(!is_theme_change(LPARAM(other.as_ptr() as isize)));
        assert!(!is_theme_change(LPARAM(0)));
    }
}
