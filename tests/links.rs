// These tests need a filesystem with reflinks and dedupe, so they are ignored by default. To run
// them, point REFLICATE_TEST_DIR at a directory on XFS or btrfs:
// REFLICATE_TEST_DIR=/mnt/test cargo test --test links -- --ignored
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

// Some kernels dedupe at most 16 MiB per call. The odd byte leaves the last block partially filled.
const SIZE: usize = (17 << 20) + 1;

fn data(seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut bytes = Vec::with_capacity(SIZE + 8);
    while bytes.len() < SIZE {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        bytes.extend(state.to_be_bytes());
    }
    bytes.truncate(SIZE);
    bytes
}

fn extents(path: &Path) -> Vec<(u64, u64, u64)> {
    let file = fs::File::open(path).unwrap();
    file.sync_data().unwrap();
    fiemap::Fiemap::new(&file)
        .map(|extent| extent.unwrap())
        .map(|e| (e.fe_logical, e.fe_physical, e.fe_length))
        .collect()
}

fn inode(path: &Path) -> u64 {
    path.metadata().unwrap().ino()
}

fn reflicate(directory: &Path, flags: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_reflicate"))
        .args(flags)
        .arg(directory)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "reflicate failed: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

// Creates identical files a and b and a different file c, links them and returns a and b.
fn link_files(name: &str, flags: &[&str]) -> (PathBuf, PathBuf) {
    let base = std::env::var_os("REFLICATE_TEST_DIR").expect("REFLICATE_TEST_DIR is not set");
    let directory = Path::new(&base).join(format!("reflicate-{name}-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|file| directory.join(file));
    let (same, different) = (data(1), data(2));
    fs::write(&a, &same).unwrap();
    fs::write(&b, &same).unwrap();
    fs::write(&c, &different).unwrap();
    assert_ne!(extents(&a), extents(&b));

    let first_run = reflicate(&directory, flags);
    assert!(first_run.contains("17.0 MiB saved"), "{first_run}");
    let second_run = reflicate(&directory, flags);
    assert!(second_run.contains("0 bytes saved"), "{second_run}");

    assert!(fs::read(&a).unwrap() == same);
    assert!(fs::read(&b).unwrap() == same);
    assert!(fs::read(&c).unwrap() == different);
    assert_eq!(extents(&a), extents(&b));
    assert_ne!(extents(&a), extents(&c));
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
    (a, b)
}

fn remove_files(file: &Path) {
    fs::remove_dir_all(file.parent().unwrap()).unwrap();
}

#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn dedupe_shares_extents() {
    let (a, b) = link_files("dedupe", &[]);
    assert_ne!(inode(&a), inode(&b));
    remove_files(&a);
}

#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn fast_shares_extents() {
    let (a, b) = link_files("fast", &["--fast"]);
    assert_ne!(inode(&a), inode(&b));
    remove_files(&a);
}

#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn hardlinks_share_an_inode() {
    let (a, b) = link_files("hardlinks", &["--hardlinks"]);
    assert_eq!(inode(&a), inode(&b));
    remove_files(&a);
}

// btrfs stores tiny files inline in its metadata, so they have no extents to compare.
#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn hardlinks_work_without_extents() {
    let base = std::env::var_os("REFLICATE_TEST_DIR").expect("REFLICATE_TEST_DIR is not set");
    let directory = Path::new(&base).join(format!("reflicate-tiny-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let [a, b] = ["a", "b"].map(|file| directory.join(file));
    fs::write(&a, "tiny").unwrap();
    fs::write(&b, "tiny").unwrap();

    let first_run = reflicate(&directory, &["--hardlinks"]);
    assert!(first_run.contains("4 bytes saved"), "{first_run}");
    let second_run = reflicate(&directory, &["--hardlinks"]);
    assert!(second_run.contains("0 bytes saved"), "{second_run}");
    assert_eq!(inode(&a), inode(&b));
    remove_files(&a);
}

#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn dedupe_works_on_read_only_files() {
    let base = std::env::var_os("REFLICATE_TEST_DIR").expect("REFLICATE_TEST_DIR is not set");
    let directory = Path::new(&base).join(format!("reflicate-readonly-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let [a, b] = ["a", "b"].map(|file| directory.join(file));
    for file in [&a, &b] {
        fs::write(file, data(1)).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o444)).unwrap();
    }

    let output = reflicate(&directory, &[]);
    assert!(output.contains("17.0 MiB saved"), "{output}");
    assert_eq!(extents(&a), extents(&b));
    remove_files(&a);
}

fn clone_file(src: &Path, dest: &Path) {
    let status = Command::new("cp")
        .arg("--reflink=always")
        .args([src, dest])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn extents_shared_with_other_files_are_not_saved() {
    let base = std::env::var_os("REFLICATE_TEST_DIR").expect("REFLICATE_TEST_DIR is not set");
    let directory = Path::new(&base).join(format!("reflicate-shared-{}", std::process::id()));
    let scanned = directory.join("scanned");
    fs::create_dir_all(&scanned).unwrap();
    // Either file may become the source, so both share their first 16 MiB with an outside file.
    let bytes = data(1);
    let (head, tail) = bytes.split_at(16 << 20);
    for name in ["a", "b"] {
        let path = scanned.join(name);
        fs::write(&path, head).unwrap();
        clone_file(&path, &directory.join(name));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(tail).unwrap();
        fs::hard_link(&path, scanned.join(format!("{name}2"))).unwrap();
    }

    let dry_run = reflicate(&scanned, &["--dry-run"]);
    assert!(dry_run.contains("1.0 MiB would save"), "{dry_run}");
    let real_run = reflicate(&scanned, &[]);
    assert!(real_run.contains("1.0 MiB saved"), "{real_run}");
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
#[ignore = "needs REFLICATE_TEST_DIR on XFS or btrfs"]
fn extents_shared_within_the_group_are_saved_once() {
    let base = std::env::var_os("REFLICATE_TEST_DIR").expect("REFLICATE_TEST_DIR is not set");
    let directory = Path::new(&base).join(format!("reflicate-clones-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    for (name, clone) in [("a", "a2"), ("b", "b2")] {
        fs::write(directory.join(name), data(1)).unwrap();
        clone_file(&directory.join(name), &directory.join(clone));
    }

    let output = reflicate(&directory, &[]);
    assert!(output.contains("\n17.0 MiB saved"), "{output}");
    fs::remove_dir_all(&directory).unwrap();
}
