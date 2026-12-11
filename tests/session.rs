//! Reopening the images a viewer had open: a headless viewer given
//! `SEER_SESSION_DIR` saves them there, and the next viewer started on the
//! same instance with no files reopens them.

use std::path::Path;

use seer::protocol::ListReply;
use seer::testutil::{HeadlessViewer, Rgba, TempDir, solid};

const SEERW: &str = env!("CARGO_BIN_EXE_seerw");
const SEER: &str = env!("CARGO_BIN_EXE_seer");

/// Starts a viewer on `instance` with `args`, saving its session in
/// `sessions`.
fn viewer(instance: Option<&str>, args: &[&Path], sessions: &TempDir) -> HeadlessViewer {
    let env = [("SEER_SESSION_DIR", sessions.path().to_str().unwrap())];
    match instance {
        Some(instance) => {
            HeadlessViewer::start_on(Path::new(SEERW), Path::new(SEER), instance, args, &env)
        }
        None => HeadlessViewer::start_with_env(Path::new(SEERW), Path::new(SEER), args, &env),
    }
    .expect("the viewer starts")
}

/// Each image's file name and group, in order, and the selected image's
/// file name.
fn summary(list: &ListReply) -> (Vec<(String, Option<String>)>, Option<String>) {
    let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
    let images = list
        .images
        .iter()
        .map(|image| (name(&image.path), image.group.clone()))
        .collect();
    let selected = list.selected.map(|id| {
        let image = list.images.iter().find(|image| image.id == id).unwrap();
        name(&image.path)
    });
    (images, selected)
}

#[test]
fn a_viewer_started_with_no_files_reopens_what_was_open() {
    let dir = TempDir::new().unwrap();
    let sessions = TempDir::new().unwrap();
    let [a, b, c, d] =
        ["a.png", "b.png", "c.png", "d.png"].map(|name| solid(dir.path(), name, Rgba::RED));

    let first = viewer(None, &[&a, &b, &c, &d], &sessions);
    let instance = first.instance().to_owned();
    let opened = first.seer([
        Path::new("open"),
        Path::new("--group"),
        Path::new("run"),
        &c,
        &d,
    ]);
    assert!(opened.status.success());
    let opened = first.seer([Path::new("open"), &c]);
    assert!(opened.status.success());
    let expected = summary(&first.list());
    assert!(first.quit().success());

    // A file deleted since is left out.
    std::fs::remove_file(&a).unwrap();
    let second = viewer(Some(&instance), &[], &sessions);
    let list = second.wait_for(|list| list.images.len() == 3);
    let (mut images, selected) = expected;
    images.remove(0);
    assert_eq!(summary(&list), (images, selected));
    assert_eq!(list.images[1].group.as_deref(), Some("run"));
    assert!(second.quit().success());

    // `--no-restore`, as `seer open` starts the viewer, starts it empty, and
    // files given start it with only those.
    let third = viewer(Some(&instance), &[Path::new("--no-restore")], &sessions);
    assert!(third.list().images.is_empty());
    assert!(third.quit().success());
    let fourth = viewer(Some(&instance), &[&b], &sessions);
    assert_eq!(fourth.list().images.len(), 1);
    assert!(fourth.quit().success());
}

#[test]
fn a_headless_viewer_without_a_session_directory_saves_nothing() {
    let dir = TempDir::new().unwrap();
    let a = solid(dir.path(), "a.png", Rgba::RED);
    let first = HeadlessViewer::start(Path::new(SEERW), Path::new(SEER), &[&a]).unwrap();
    let instance = first.instance().to_owned();
    first.list();
    assert!(first.quit().success());
    let second = HeadlessViewer::start_on(
        Path::new(SEERW),
        Path::new(SEER),
        &instance,
        Vec::<&Path>::new(),
        &[],
    )
    .unwrap();
    assert!(second.list().images.is_empty());
    assert!(second.quit().success());
}
