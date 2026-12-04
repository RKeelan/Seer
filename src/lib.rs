//! Seer, a single-window image viewer for Windows.
//!
//! The crate builds two executables over this one library: `seerw.exe`, the
//! viewer (see [`viewer`]), and `seer.exe`, the command line that drives it
//! over a named pipe (see [`cli`]). Logic that can be tested without the
//! desktop lives in modules with no window or graphics types: [`model`],
//! [`protocol`] and the argument parsing in [`cli`] and [`viewer::args`].
//! [`model::set::DiskFiles`], the real side of the model's [`model::set::Files`]
//! seam, is the one part of these that reads the file system.

pub mod cli;
pub mod decode;
pub mod error;
pub mod install;
pub mod ipc;
pub mod model;
pub mod protocol;
pub mod registry;
pub mod render;
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;
pub mod viewer;

use std::path::PathBuf;

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

pub use error::{Error, ErrorCode, Result};

/// The program's name and version, as shown by `seer --version` and
/// `seerw --version`.
pub fn version_line() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

/// Joins this thread to COM's multithreaded apartment, if it is in no
/// apartment yet.
pub fn init_com() {
    // SAFETY: initialising COM has no preconditions. It reports S_FALSE or
    // RPC_E_CHANGED_MODE when COM is already initialised on this thread, and
    // COM is usable either way, so the result is ignored.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// `%LOCALAPPDATA%`, or `None` if it is not set or is empty.
pub(crate) fn local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|local| !local.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_line_names_the_program_and_version() {
        assert_eq!(
            version_line(),
            format!("seer {}", env!("CARGO_PKG_VERSION"))
        );
    }
}
