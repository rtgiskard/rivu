use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn tags(path: &Path, directory: &Path, edit: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rivu"));
    command
        .arg("--json")
        .arg("--data-dir")
        .arg(directory.join("no-server"))
        .arg("--config")
        .arg(directory.join("invalid.toml"))
        .args(["library", "tags"])
        .arg(path);
    if edit {
        command.args(["--title", "Edited title"]);
    }
    command.output().unwrap()
}

fn success_json(output: Output) -> serde_json::Value {
    assert!(output.status.success(), "stderr: {:?}", output.stderr);
    assert!(output.stderr.is_empty(), "stderr: {:?}", output.stderr);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_json_path(value: &serde_json::Value, path: &Path) {
    if let Some(path) = path.to_str() {
        assert_eq!(value, path);
    } else {
        let bytes: Vec<u8> = serde_json::from_value(value["unix_bytes"].clone()).unwrap();
        assert_eq!(bytes, path.as_os_str().as_bytes());
    }
}

fn entries(directory: &Path) -> BTreeSet<PathBuf> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn assert_replaced(path: &Path, directory: &Path) {
    let parent = path.parent().unwrap();
    let before = entries(parent);
    let replaced = success_json(tags(path, directory, true));
    assert_eq!(replaced["outcome"], "replaced");
    assert_json_path(&replaced["path"], path);
    assert_eq!(entries(parent), before);
    assert!(replaced.get("backup_path").is_none());
}

fn assert_edited_title(path: &Path, directory: &Path) {
    let read = success_json(tags(path, directory, false));
    assert_json_path(&read["path"], path);
    assert_eq!(read["tags"]["title"], "Edited title");
}

fn assert_missing_file_error(path: &Path, directory: &Path) {
    fs::remove_file(path).unwrap();
    let failure = tags(path, directory, true);
    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&failure.stderr).unwrap();
    assert_eq!(value["outcome"], "before_replace");
    assert_json_path(&value["path"], path);
    assert!(value.get("backup_path").is_none());
}

#[test]
fn offline_tag_json_preserves_paths_and_replacement_facts() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    fs::write(directory.join("invalid.toml"), "invalid config [").unwrap();
    let path = directory.join("音楽.wav");
    rivu_audio::test_support::write_i16_wav(&path, 1, 8_000, [0]).unwrap();

    let original = fs::read(&path).unwrap();
    let read = success_json(tags(&path, directory, false));
    assert_json_path(&read["path"], &path);
    assert_eq!(fs::read(&path).unwrap(), original);

    assert_replaced(&path, directory);
    assert_edited_title(&path, directory);
    let edited = fs::read(&path).unwrap();
    let entries_before_unchanged = entries(directory);
    let unchanged = success_json(tags(&path, directory, true));
    assert_eq!(unchanged["outcome"], "unchanged");
    assert_json_path(&unchanged["path"], &path);
    assert_eq!(fs::read(&path).unwrap(), edited);
    assert_eq!(entries(directory), entries_before_unchanged);
    assert_missing_file_error(&path, directory);

    let path = directory.join(OsStr::from_bytes(b"track-\xff.wav"));
    rivu_audio::test_support::write_i16_wav(&path, 1, 8_000, [0]).unwrap();
    assert_replaced(&path, directory);
    assert_edited_title(&path, directory);

    let parent = directory.join(OsStr::from_bytes(b"parent-\xff"));
    fs::create_dir(&parent).unwrap();
    let path = parent.join("音楽.wav");
    rivu_audio::test_support::write_i16_wav(&path, 1, 8_000, [0]).unwrap();
    assert_replaced(&path, directory);
    let file = rivu_utils::regular_file::RegularFile::open(&path).unwrap();
    let written = rivu_metadata::read_tags(&file, rivu_metadata::TagEncoding::Declared)
        .unwrap()
        .unwrap();
    assert_eq!(written.title.as_deref(), Some("Edited title"));
    assert_missing_file_error(&path, directory);
    assert!(!directory.join("no-server").exists());
}
