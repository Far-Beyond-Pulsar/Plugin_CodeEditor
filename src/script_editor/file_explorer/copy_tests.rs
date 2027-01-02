//! Copy + Paste and New File leave the files that are there alone.

#![cfg_attr(test, expect(clippy::disallowed_methods))]

use super::*;
// `gpui::*` brings a `test` attribute that would shadow the built-in one.
use core::prelude::v1::test;

/// An explorer of a fresh project holding `files`, each with its own name as
/// text.
fn explorer<'a>(
    name: &str,
    files: &[&str],
    cx: &'a mut TestAppContext,
) -> (Entity<FileExplorer>, PathBuf, &'a mut VisualTestContext) {
    cx.update(ui::init);
    let root = std::env::temp_dir().join(format!("pulsar_copies_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    for file in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, file).unwrap();
    }
    let mut created = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let explorer = cx.new(|cx| FileExplorer::new(window, cx));
        created = Some(explorer.clone());
        ui::Root::new(explorer.into(), window, cx)
    });
    let explorer = created.expect("the explorer was created");
    explorer.update(cx, |explorer, _| explorer.project_root = Some(root.clone()));
    (explorer, root, cx)
}

fn copy_and_paste(
    explorer: &Entity<FileExplorer>,
    path: &Path,
    folder: &Path,
    cx: &mut VisualTestContext,
) {
    explorer.update_in(cx, |explorer, window, cx| {
        explorer.copy_file(path.to_path_buf(), window, cx);
        explorer.paste_file(folder.to_path_buf(), window, cx);
    });
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[gpui::test]
fn a_pasted_file_gets_a_free_name(cx: &mut TestAppContext) {
    let (explorer, root, cx) = explorer("file", &["a.txt", "x/a.txt"], cx);
    copy_and_paste(&explorer, &root.join("a.txt"), &root.join("x"), cx);
    assert_eq!(read(root.join("x/a.txt")), "x/a.txt", "not replaced");
    assert_eq!(read(root.join("x/a copy.txt")), "a.txt");

    // Into its own folder, twice.
    copy_and_paste(&explorer, &root.join("a.txt"), &root, cx);
    copy_and_paste(&explorer, &root.join("a.txt"), &root, cx);
    for name in ["a.txt", "a copy.txt", "a copy 2.txt"] {
        assert_eq!(read(root.join(name)), "a.txt");
    }
}

#[gpui::test]
fn a_pasted_folder_is_not_merged_into_one_that_is_there(cx: &mut TestAppContext) {
    let (explorer, root, cx) = explorer("folder", &["x/a.txt", "y/x/a.txt"], cx);
    copy_and_paste(&explorer, &root.join("x"), &root.join("y"), cx);
    assert_eq!(read(root.join("y/x/a.txt")), "y/x/a.txt");
    assert_eq!(read(root.join("y/x copy/a.txt")), "x/a.txt");
}

#[gpui::test]
fn a_folder_is_not_pasted_into_itself(cx: &mut TestAppContext) {
    // Long, so that copies in copies soon reach the longest path there is.
    let name = "x".repeat(200);
    let (explorer, root, cx) = explorer("itself", &[&format!("{name}/a.txt")], cx);
    let folder = root.join(&name);
    copy_and_paste(&explorer, &folder, &folder, cx);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
}

#[gpui::test]
fn a_new_file_does_not_empty_one_that_is_there(cx: &mut TestAppContext) {
    let files = ["new_file.rs", "x/new_file.txt"];
    let (explorer, root, cx) = explorer("new", &files, cx);
    explorer.update_in(cx, |explorer, window, cx| {
        explorer.create_new_file(window, cx);
        explorer.create_file_in_directory(root.join("x"), window, cx);
    });
    for file in files {
        assert_eq!(read(root.join(file)), file);
    }
    assert_eq!(read(root.join("new_file copy.rs")), "");
    assert_eq!(read(root.join("x/new_file copy.txt")), "");
}
