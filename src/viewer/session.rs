//! Saving the open images, and reopening them when the viewer next starts on
//! the same instance with nothing to open (see [`crate::model::session`]).
//!
//! Each instance's session is `<instance>.json` in `%LOCALAPPDATA%\Seer\sessions`.
//! A headless viewer saves and restores only when `SEER_SESSION_DIR` names a
//! directory to use instead, so tests never touch the user's sessions.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::ipc::instance::InstanceName;
use crate::model::session::Session;

/// A session file, and what was last written to it.
#[derive(Debug)]
pub struct SessionFile {
    path: PathBuf,
    written: Option<Session>,
}

impl SessionFile {
    /// `instance`'s session file for a viewer, or `None` if it has none: a
    /// headless viewer without `SEER_SESSION_DIR`, or one where
    /// `LOCALAPPDATA` is not set.
    pub fn for_viewer(headless: bool, instance: &InstanceName) -> Option<Self> {
        let directory = match std::env::var_os("SEER_SESSION_DIR").filter(|dir| !dir.is_empty()) {
            Some(directory) => PathBuf::from(directory),
            None if headless => return None,
            None => crate::local_app_data()?.join("Seer").join("sessions"),
        };
        Some(SessionFile::new(&directory, instance))
    }

    /// `instance`'s session file in `directory`.
    pub fn new(directory: &Path, instance: &InstanceName) -> Self {
        SessionFile {
            path: directory.join(format!("{}.json", instance.as_str())),
            written: None,
        }
    }

    /// The saved session, or an empty one if there is none or it cannot be
    /// read.
    pub fn load(&self) -> Session {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes `session`, unless it is what was last written. The file is
    /// replaced whole, so a viewer that stops part-way leaves the old one.
    pub fn save(&mut self, session: Session) -> Result<()> {
        if self.written.as_ref() == Some(&session) {
            return Ok(());
        }
        if let Some(directory) = self.path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let partial = self.path.with_extension("json.partial");
        std::fs::write(&partial, serde_json::to_vec_pretty(&session)?)?;
        std::fs::rename(&partial, &self.path).map_err(|error| {
            Error::unexpected(format!(
                "could not save the session to {}: {error}",
                self.path.display()
            ))
        })?;
        self.written = Some(session);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::session::SavedImage;
    use crate::testutil::TempDir;

    fn session(paths: &[&str]) -> Session {
        Session {
            images: paths
                .iter()
                .map(|path| SavedImage {
                    path: PathBuf::from(path),
                    caption: None,
                    group: None,
                })
                .collect(),
            selected: Some(0),
        }
    }

    #[test]
    fn sessions_are_saved_per_instance_and_loaded_back() {
        let dir = TempDir::new().unwrap();
        let directory = dir.join("sessions");
        let first = InstanceName::new("first").unwrap();
        let mut file = SessionFile::new(&directory, &first);
        // Nothing saved loads as empty.
        assert_eq!(file.load(), Session::default());

        file.save(session(&[r"C:\a.png"])).unwrap();
        assert_eq!(file.load(), session(&[r"C:\a.png"]));
        let other = SessionFile::new(&directory, &InstanceName::new("other").unwrap());
        assert_eq!(other.load(), Session::default());

        // A session the same as the last written is not written again.
        std::fs::remove_file(directory.join("first.json")).unwrap();
        file.save(session(&[r"C:\a.png"])).unwrap();
        assert!(!directory.join("first.json").exists());
        file.save(session(&[r"C:\b.png"])).unwrap();
        assert_eq!(
            SessionFile::new(&directory, &first).load(),
            session(&[r"C:\b.png"])
        );

        // A file that is not a session loads as empty.
        std::fs::write(directory.join("first.json"), "not json").unwrap();
        assert_eq!(file.load(), Session::default());
    }

    #[test]
    fn a_session_that_cannot_be_written_is_an_error() {
        let dir = TempDir::new().unwrap();
        // A directory where the file would go stops the rename.
        std::fs::create_dir(dir.join("blocked.json")).unwrap();
        std::fs::write(dir.join("blocked.json").join("inside"), "").unwrap();
        let mut file = SessionFile::new(dir.path(), &InstanceName::new("blocked").unwrap());
        let error = file.save(session(&[r"C:\a.png"])).unwrap_err();
        assert!(
            error.message.contains("could not save the session"),
            "{error}"
        );
    }
}
