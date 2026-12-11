//! The images a viewer has open, as saved for the next viewer on the same
//! instance to reopen when it starts with nothing to open.
//!
//! A session records each image's path, caption and group, in set order, and
//! which image is selected. Zoom, rotation, marks and compare view are not
//! kept.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::set::OpenSet;
use crate::protocol::{OpenFile, Request};

/// The images open in a viewer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The images, in set order.
    pub images: Vec<SavedImage>,
    /// The index in `images` of the selected image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<usize>,
}

/// An image in a [`Session`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedImage {
    /// The path it was opened by.
    pub path: PathBuf,
    /// The caption shown with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// The group it belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl Session {
    /// The images in `set` whose paths `keep` accepts, and the selected one
    /// if it is among them.
    pub fn of(set: &OpenSet, keep: impl Fn(&Path) -> bool) -> Self {
        let mut session = Session::default();
        for entry in set.iter().filter(|entry| keep(&entry.path)) {
            if set.selected() == Some(entry.id) {
                session.selected = Some(session.images.len());
            }
            session.images.push(SavedImage {
                path: entry.path.clone(),
                caption: entry.caption.clone(),
                group: entry.group.clone(),
            });
        }
        session
    }

    /// The requests that open the session's images in an empty viewer, in
    /// order, in their groups, and then select the selected one.
    ///
    /// Each run of images in the same group, or in none, is one request. The
    /// last request opens the selected image again, which leaves its caption
    /// and group as they are and selects it.
    pub fn requests(&self, activate: bool) -> Vec<Request> {
        let open = |files: Vec<OpenFile>, group: Option<String>| Request::Open {
            files,
            group,
            compare: false,
            activate,
            select: None,
        };
        let mut requests = Vec::new();
        for run in self.images.chunk_by(|a, b| a.group == b.group) {
            let files = run
                .iter()
                .map(|image| OpenFile {
                    path: image.path.clone(),
                    caption: image.caption.clone(),
                })
                .collect();
            requests.push(open(files, run[0].group.clone()));
        }
        if let Some(image) = self.selected.and_then(|index| self.images.get(index)) {
            let file = OpenFile {
                path: image.path.clone(),
                caption: None,
            };
            requests.push(open(vec![file], None));
        }
        requests
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::set::PathKey;

    fn image(path: &str, caption: Option<&str>, group: Option<&str>) -> SavedImage {
        SavedImage {
            path: PathBuf::from(path),
            caption: caption.map(str::to_owned),
            group: group.map(str::to_owned),
        }
    }

    fn files(request: &Request) -> (Vec<&Path>, Option<&str>) {
        let Request::Open { files, group, .. } = request else {
            panic!("not an open request: {request:?}");
        };
        (
            files.iter().map(|file| file.path.as_path()).collect(),
            group.as_deref(),
        )
    }

    #[test]
    fn a_session_keeps_the_set_in_order_without_what_is_left_out() {
        let mut set = OpenSet::new();
        for (path, caption, group) in [
            (r"C:\a.png", None, None),
            (r"C:\b.png", Some("before"), Some("run")),
            (r"C:\pasted\c.png", None, None),
            (r"C:\d.png", None, Some("run")),
        ] {
            set.add(
                PathBuf::from(path),
                PathKey::new(Path::new(path)),
                caption.map(str::to_owned),
                group.map(str::to_owned),
            );
        }
        let d = set.find(&PathKey::new(Path::new(r"C:\d.png"))).unwrap();
        set.select(d);

        let session = Session::of(&set, |path| !path.starts_with(r"C:\pasted"));
        assert_eq!(
            session,
            Session {
                images: vec![
                    image(r"C:\a.png", None, None),
                    image(r"C:\b.png", Some("before"), Some("run")),
                    image(r"C:\d.png", None, Some("run")),
                ],
                selected: Some(2),
            }
        );
        // A selected image left out leaves nothing selected.
        let session = Session::of(&set, |path| !path.ends_with("d.png"));
        assert_eq!(session.selected, None);
    }

    #[test]
    fn a_session_round_trips_through_json_leaving_out_what_is_unset() {
        let session = Session {
            images: vec![image(r"C:\a.png", None, None)],
            selected: None,
        };
        let json = serde_json::to_string(&session).unwrap();
        assert_eq!(json, r#"{"images":[{"path":"C:\\a.png"}]}"#);
        assert_eq!(serde_json::from_str::<Session>(&json).unwrap(), session);
    }

    #[test]
    fn requests_open_each_run_of_a_group_and_then_select() {
        let session = Session {
            images: vec![
                image(r"C:\a.png", None, None),
                image(r"C:\b.png", None, None),
                image(r"C:\c.png", Some("before"), Some("run")),
                image(r"C:\d.png", None, Some("run")),
                image(r"C:\e.png", None, None),
            ],
            selected: Some(3),
        };
        let requests = session.requests(true);
        let opened: Vec<_> = requests.iter().map(files).collect();
        assert_eq!(
            opened,
            [
                (vec![Path::new(r"C:\a.png"), Path::new(r"C:\b.png")], None),
                (
                    vec![Path::new(r"C:\c.png"), Path::new(r"C:\d.png")],
                    Some("run")
                ),
                (vec![Path::new(r"C:\e.png")], None),
                (vec![Path::new(r"C:\d.png")], None),
            ]
        );
        let Request::Open {
            files, activate, ..
        } = &requests[1]
        else {
            unreachable!()
        };
        assert_eq!(files[0].caption.as_deref(), Some("before"));
        assert!(*activate);

        // With nothing selected, there is no request to select.
        let session = Session {
            selected: None,
            ..session
        };
        assert_eq!(session.requests(false).len(), 3);
        assert!(Session::default().requests(false).is_empty());
    }
}
