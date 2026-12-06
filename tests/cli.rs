use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const DUQ: &str = env!("CARGO_BIN_EXE_duq");

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("duq-test-{}-{id}", process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn file(&self, name: &str, size: u64) {
        File::create(self.0.join(name))
            .unwrap()
            .set_len(size)
            .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(DUQ)
            .current_dir(self.path())
            .env_remove("POSIXLY_CORRECT")
            .args(args)
            .output()
            .unwrap()
    }

    fn stdout(&self, args: &[&str]) -> Vec<u8> {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        output.stdout
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path());
    }
}

#[test]
fn lists_nested_sizes_and_root_files_in_the_current_format() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path().join("empty")).unwrap();
    fs::create_dir_all(fixture.path().join("branch/nested/deep")).unwrap();
    fixture.file("branch/nested/deep/data", 1024);
    fixture.file("branch/local", 8);
    fs::hard_link(
        fixture.path().join("branch/local"),
        fixture.path().join("branch/copy"),
    )
    .unwrap();
    symlink("..", fixture.path().join("branch/nested/loop")).unwrap();
    symlink("missing", fixture.path().join("dangling")).unwrap();
    symlink("branch", fixture.path().join("link")).unwrap();
    fixture.file("root file", 512);
    fixture.file("large", 4096);

    assert_eq!(
        fixture.stdout(&[]),
        b"   0 empty/\n   6 link -> branch\n   7 dangling -> missing\n 512 root file\n1042 branch/\n4096 large\n5663 total\n"
    );
    assert_eq!(
        fixture.stdout(&["-ur"]),
        b"    4K large\n1.018K branch/\n  512B root file\n    7B dangling -> missing\n    6B link -> branch\n    0B empty/\n 5.53K total\n"
    );
    assert_eq!(
        fixture.stdout(&["--directories-only", "--kilobytes=1"]),
        b"1042 branch/\n1042 total\n"
    );
    assert_eq!(
        fixture.stdout(&["-fK0.5"]),
        b" 512 root file\n4096 large\n4608 total\n"
    );
}

#[test]
fn limits_sorted_entries_and_keeps_the_filtered_total() {
    let fixture = Fixture::new();
    fixture.file("small", 1);
    fixture.file("medium", 20);
    fixture.file("large", 30);

    assert_eq!(
        fixture.stdout(&["--max-lines=2"]),
        b"20 medium\n30 large\n51 total\n"
    );
    assert_eq!(
        fixture.stdout(&["-rn2"]),
        b"20 medium\n 1 small\n51 total\n"
    );
    assert_eq!(fixture.stdout(&["-rn1", "-B20"]), b"20 medium\n50 total\n");
    assert_eq!(fixture.stdout(&["-n", "0"]), b"51 total\n");
    assert_eq!(fixture.stdout(&["-n", "10"]), fixture.stdout(&[]));
    assert_eq!(fixture.run(&["--max-lines=-1"]).status.code(), Some(1));
    assert_eq!(fixture.run(&["-n"]).status.code(), Some(1));
}

#[test]
fn handles_a_single_target_and_empty_results() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path().join("empty")).unwrap();
    fixture.file("-name", 128);
    symlink("-name", fixture.path().join("link")).unwrap();

    assert_eq!(fixture.stdout(&["--", "-name"]), b"128 -name\n128 total\n");
    assert_eq!(
        fixture.stdout(&["./link", "--units"]),
        b"5B link -> -name\n5B total\n"
    );
    assert!(fixture.stdout(&["empty/"]).is_empty());
    assert!(fixture.stdout(&["-d", "./link"]).is_empty());
    assert!(fixture.stdout(&["-B129"]).is_empty());

    let missing = fixture.run(&["missing"]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(missing.stderr, b"Error: 'missing' does not exist.\n");
}

#[test]
fn formats_sizes_across_unit_boundaries() {
    let fixture = Fixture::new();
    fixture.file("boundary", 1024 * 1024 - 1);
    fixture.file("medium", 2304 * 1024);
    fixture.file("huge", 2 * 1024 * 1024 * 1024);

    assert_eq!(
        fixture.stdout(&["-u"]),
        b"1023.999K boundary\n    2.25M medium\n       2G huge\n   2.003G total\n"
    );
}

#[test]
fn handles_help_version_and_conflicting_flags() {
    let fixture = Fixture::new();
    assert_eq!(fixture.stdout(&["--version"]), b"1.1.0\n");
    let help = fixture.stdout(&["-h"]);
    assert!(help.starts_with(format!("Usage: {DUQ} [OPTION] [TARGET]\n").as_bytes()));

    let types = fixture.run(&["-fd"]);
    assert_eq!(types.status.code(), Some(1));
    assert_eq!(types.stderr, b"Error: Cannot combine -f and -d options.\n");

    let units = fixture.run(&["-B0", "-M2"]);
    assert_eq!(units.status.code(), Some(1));
    assert_eq!(
        units.stderr,
        b"Error: Only one of -B, -K, -M, -G, or -T options can be specified.\n"
    );
}

#[test]
fn collects_all_subfolders_in_a_wide_tree() {
    let fixture = Fixture::new();
    for index in 0..96 {
        let branch = format!("tree/{index}/nested/deep");
        fs::create_dir_all(fixture.path().join(&branch)).unwrap();
        fixture.file(&format!("{branch}/data"), index + 1);
    }
    fixture.file("root", 1);

    assert_eq!(fixture.stdout(&[]), b"   1 root\n4656 tree/\n4657 total\n");
}

#[test]
fn counts_every_entry_in_a_large_directory() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path().join("tree/subdir")).unwrap();
    for index in 0..2048 {
        fixture.file(&format!("tree/file-{index:04}"), index + 1);
    }
    fixture.file("tree/subdir/data", 40);
    symlink("missing", fixture.path().join("tree/link")).unwrap();

    assert_eq!(fixture.stdout(&[]), b"2098223 tree/\n2098223 total\n");
}

#[test]
fn keeps_equal_sizes_in_root_directory_order() {
    let fixture = Fixture::new();
    fixture.file("file", 4);
    fs::create_dir(fixture.path().join("dir")).unwrap();
    fixture.file("dir/file", 4);
    fs::create_dir_all(fixture.path().join("tree/subdir")).unwrap();
    fixture.file("tree/subdir/file", 4);

    let mut expected = String::new();
    for entry in fs::read_dir(fixture.path()).unwrap() {
        let entry = entry.unwrap();
        expected.push_str(" 4 ");
        expected.push_str(&entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            expected.push('/');
        }
        expected.push('\n');
    }
    expected.push_str("12 total\n");

    assert_eq!(fixture.stdout(&[]), expected.as_bytes());
    assert_eq!(fixture.stdout(&["-r"]), expected.as_bytes());
}

#[test]
fn keeps_equal_sizes_in_order_across_root_file_batches() {
    let fixture = Fixture::new();
    for index in 0..2050 {
        fixture.file(&format!("file-{index:04}"), 4);
    }

    let mut expected = String::new();
    for entry in fs::read_dir(fixture.path()).unwrap() {
        let entry = entry.unwrap();
        expected.push_str("   4 ");
        expected.push_str(&entry.file_name().to_string_lossy());
        expected.push('\n');
    }
    expected.push_str("8200 total\n");
    assert_eq!(fixture.stdout(&["--files-only"]), expected.as_bytes());
}
