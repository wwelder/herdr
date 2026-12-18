use std::path::PathBuf;

use super::*;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(crate::persist::gram::new_id());
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn files_are_written_whole_read_listed_and_removed_in_the_folder_opened() {
    let root = TestDir::new();
    let dir = Dir::open(&root.0, &["a", "b"], true).unwrap();
    assert!(root.0.join("a").join("b").is_dir());
    assert_eq!(dir.read("x", 10).unwrap(), None);
    dir.write("x", b"first").unwrap();
    dir.write("x", b"second").unwrap();
    assert_eq!(dir.read("x", 10).unwrap().as_deref(), Some(&b"second"[..]));
    assert_eq!(
        dir.read("x", 3).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    std::fs::create_dir(root.0.join("a").join("b").join("folder")).unwrap();
    assert_eq!(
        dir.entries().unwrap(),
        vec![
            ("folder".to_owned(), Kind::Folder),
            ("x".to_owned(), Kind::File),
        ]
    );
    assert_eq!(dir.kind("x").unwrap(), Some(Kind::File));
    dir.remove_file("x").unwrap();
    assert_eq!(dir.kind("x").unwrap(), None);
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert_eq!(
            dir.read(bad, 10).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{bad:?}"
        );
    }
    // Not made unless asked.
    assert_eq!(
        Dir::open(&root.0, &["c"], false)
            .err()
            .map(|err| err.kind()),
        Some(io::ErrorKind::NotFound)
    );
}

#[cfg(unix)]
#[test]
fn nothing_is_opened_through_a_link_or_waited_on() {
    use std::os::unix::fs::symlink;
    let root = TestDir::new();
    let elsewhere = root.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("target"), "theirs").unwrap();
    // The base may be a link; what is opened inside it may not.
    symlink(&elsewhere, root.0.join("base")).unwrap();
    let base = Dir::open(&root.0.join("base"), &[], false).unwrap();
    assert_eq!(
        base.read("target", 10).unwrap().as_deref(),
        Some(&b"theirs"[..])
    );
    let dir = Dir::open(&root.0, &["store"], true).unwrap();
    symlink(&elsewhere, root.0.join("store").join("linked")).unwrap();
    assert!(dir.sub("linked", false).is_err());
    assert!(dir.sub("linked", true).is_err());
    symlink(elsewhere.join("target"), root.0.join("store").join("file")).unwrap();
    assert!(dir.read("file", 10).is_err());
    dir.write("file", b"mine").unwrap();
    assert_eq!(std::fs::read(elsewhere.join("target")).unwrap(), b"theirs");
    assert_eq!(dir.read("file", 10).unwrap().as_deref(), Some(&b"mine"[..]));
    assert_eq!(
        dir.entries()
            .unwrap()
            .into_iter()
            .find(|(name, _)| name == "linked"),
        Some(("linked".to_owned(), Kind::Other))
    );
    // A FIFO is neither waited on nor read.
    let fifo = root.0.join("store").join("fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    assert!(dir.read("fifo", 10).is_err());
}

#[test]
fn a_folder_is_locked_through_its_handle_and_nothing_is_made_for_it() {
    let root = TestDir::new();
    let one = Dir::open(&root.0, &["store"], true).unwrap();
    let other = Dir::open(&root.0, &["store"], false).unwrap();
    assert!(one.lock(Lock::TryWrite).unwrap());
    assert!(!other.lock(Lock::TryWrite).unwrap());
    drop(one);
    assert!(other.lock(Lock::TryWrite).unwrap());
    drop(other);
    // Readers share it; a writer waits for them.
    let reader = Dir::open(&root.0, &["store"], false).unwrap();
    let another = Dir::open(&root.0, &["store"], false).unwrap();
    assert!(reader.lock(Lock::TryRead).unwrap());
    assert!(another.lock(Lock::TryRead).unwrap());
    let writer = Dir::open(&root.0, &["store"], false).unwrap();
    assert!(!writer.lock(Lock::TryWrite).unwrap());
    drop((reader, another));
    assert!(writer.lock(Lock::TryWrite).unwrap());
    assert!(writer.entries().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn a_folder_moved_and_replaced_by_a_link_redirects_nothing() {
    let root = TestDir::new();
    let dir = Dir::open(&root.0, &["store"], true).unwrap();
    dir.write("record", b"one").unwrap();
    // Moved away and linked back, as a hook might while herdr waits on it.
    let moved = root.0.join("moved");
    std::fs::rename(root.0.join("store"), &moved).unwrap();
    let elsewhere = root.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, root.0.join("store")).unwrap();
    dir.write("note", b"two").unwrap();
    dir.remove_file("record").unwrap();
    assert!(moved.join("note").exists());
    assert!(!moved.join("record").exists());
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_eq!(
        dir.entries().unwrap(),
        vec![("note".to_owned(), Kind::File)]
    );
    // Opened afresh, the store is the link now, and refused.
    assert!(Dir::open(&root.0, &["store"], false).is_err());
}
