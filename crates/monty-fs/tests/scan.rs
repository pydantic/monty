//! Tests for `Path.scan` against mounts: what each mode returns, what a glob
//! pattern prunes, and that symlinks and `..` never reach outside the mount.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
use std::{fs, iter::repeat_n, time::Duration};

use monty_fs::{Mount, MountCallOutcome, MountError, MountMode, MountTable, OverlayState};
use monty_types::{
    ExcType, MontyException, MontyObject, MontyPath, OsFunctionCall, PathStringDataArgs, RenameCallArgs, ScanArgs,
    scan::{EntryInfo, GlobSelector, ScanEntry, ScanReply, ScanTree, parse_scan_reply},
};
use tempfile::TempDir;

#[expect(dead_code, reason = "shared helper module; not every test crate uses all of it")]
mod common;
use common::{symlink_dir, symlink_file, symlinks_supported};

/// Creates the tree every test scans.
///
/// ```text
/// tmpdir/
///   a.txt
///   b.py
///   sub/
///     c.txt
///     deep/
///       d.py
/// ```
fn create_tree() -> TempDir {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    fs::write(p.join("a.txt"), "a").unwrap();
    fs::write(p.join("b.py"), "b").unwrap();
    fs::create_dir_all(p.join("sub/deep")).unwrap();
    fs::write(p.join("sub/c.txt"), "c").unwrap();
    fs::write(p.join("sub/deep/d.py"), "d").unwrap();
    dir
}

/// Mounts `dir` at `/mnt` in `mode`.
fn mount(dir: &TempDir, mode: MountMode) -> MountTable {
    let mut table = MountTable::new();
    table.mount("/mnt", dir.path(), mode, None).unwrap();
    table
}

/// Every mode a scan must behave the same in.
fn all_modes() -> [MountMode; 3] {
    [
        MountMode::ReadWrite,
        MountMode::ReadOnly,
        MountMode::OverlayMemory(OverlayState::new()),
    ]
}

/// Runs a scan, returning `(path, kind)` pairs sorted by path: for a walk the
/// reply's entries, where kind is `d`(ir), `f`(ile), `D`/`F` for links to them,
/// `l` for a dangling link and `?` for anything else; for a glob the matches
/// the sandbox selects from the reply, with kind `m`.
fn scan(table: &mut MountTable, args: ScanArgs) -> Result<Vec<(String, char)>, MountError> {
    let pattern = args
        .pattern
        .clone()
        .map(|parts| (parts, args.case_sensitive, args.recurse_symlinks));
    let entries = scan_entries(table, args)?;
    let mut entries: Vec<(String, char)> = match pattern {
        Some((parts, case_sensitive, recurse_symlinks)) => {
            let selector = GlobSelector::new(&parts, case_sensitive, recurse_symlinks);
            let Ok(matches) = selector.select(&mut ScanTree::new(entries));
            matches.into_iter().map(|path| (path, 'm')).collect()
        }
        None => entries
            .into_iter()
            .map(|entry| (entry.path, kind(entry.info)))
            .collect(),
    };
    entries.sort();
    Ok(entries)
}

/// Runs a scan, returning the entries of the tree the mount replies with.
fn scan_entries(table: &mut MountTable, args: ScanArgs) -> Result<Vec<ScanEntry>, MountError> {
    let MountCallOutcome::Handled(result) = table.handle_os_call(OsFunctionCall::Scan(args)) else {
        panic!("a scan under /mnt must be handled by the mount");
    };
    match parse_scan_reply(&result?).unwrap() {
        ScanReply::Tree(entries) => Ok(entries),
        ScanReply::Matches(matches) => panic!("a mount replies with a tree, got matches {matches:?}"),
    }
}

/// The one-letter kind [`scan`] reports.
fn kind(info: EntryInfo) -> char {
    match (info.is_dir, info.is_file, info.is_symlink) {
        (true, _, false) => 'd',
        (_, true, false) => 'f',
        (true, _, true) => 'D',
        (_, true, true) => 'F',
        (false, false, true) => 'l',
        (false, false, false) => '?',
    }
}

/// `(path, kind)` pairs from string literals.
fn entries(items: &[(&str, char)]) -> Vec<(String, char)> {
    items.iter().map(|(path, kind)| ((*path).to_owned(), *kind)).collect()
}

/// A glob scan of `parts` below `path`.
fn glob(path: &str, parts: &[&str]) -> ScanArgs {
    ScanArgs::glob(
        path.into(),
        parts.iter().map(|part| (*part).to_owned()).collect(),
        None,
        false,
    )
}

#[test]
fn listing_to_depth() {
    for mode in all_modes() {
        let dir = create_tree();
        let mut table = mount(&dir, mode);
        let root_only = scan(&mut table, ScanArgs::listing("/mnt".into(), Some(0), false)).unwrap();
        assert_eq!(root_only, entries(&[("", 'd')]));
        let children = scan(&mut table, ScanArgs::listing("/mnt".into(), Some(1), false)).unwrap();
        assert_eq!(
            children,
            entries(&[("", 'd'), ("a.txt", 'f'), ("b.py", 'f'), ("sub", 'd')])
        );
        let tree = scan(&mut table, ScanArgs::listing("/mnt/".into(), None, false)).unwrap();
        assert_eq!(
            tree,
            entries(&[
                ("", 'd'),
                ("a.txt", 'f'),
                ("b.py", 'f'),
                ("sub", 'd'),
                ("sub/c.txt", 'f'),
                ("sub/deep", 'd'),
                ("sub/deep/d.py", 'f'),
            ])
        );
    }
}

#[test]
fn missing_and_file_roots() {
    for mode in all_modes() {
        let dir = create_tree();
        let mut table = mount(&dir, mode);
        let err = scan(&mut table, ScanArgs::listing("/mnt/nope".into(), None, false)).unwrap_err();
        let exc = err.into_exception();
        assert_eq!(exc.exc_type(), ExcType::FileNotFoundError);
        assert_eq!(exc.message(), Some("[Errno 2] No such file or directory: '/mnt/nope'"));
        // a file root is described, not listed, so a literal glob can test it
        let file = scan(&mut table, ScanArgs::listing("/mnt/a.txt".into(), None, false)).unwrap();
        assert_eq!(file, entries(&[("", 'f')]));
    }
}

#[test]
fn glob_replies_with_its_matches() {
    for mode in all_modes() {
        let dir = create_tree();
        let mut table = mount(&dir, mode);
        let top = scan(&mut table, glob("/mnt", &["*.txt"])).unwrap();
        assert_eq!(top, entries(&[("a.txt", 'm')]));
        // a directory matched before the last part keeps its `/` until spelled
        let deep = scan(&mut table, glob("/mnt", &["s*", "deep", "*"])).unwrap();
        assert_eq!(deep, entries(&[("sub/deep/d.py", 'm')]));
        let dirs = scan(&mut table, glob("/mnt", &["**", ""])).unwrap();
        assert_eq!(dirs, entries(&[("", 'm'), ("sub/", 'm'), ("sub/deep/", 'm')]));
        let none = scan(&mut table, glob("/mnt", &["nope", "*"])).unwrap();
        assert_eq!(none, entries(&[]));
    }
}

/// A glob's reply is the entries its pattern reaches, each once: what the
/// pattern leaves out is not sent, and what it yields repeatedly (an entry once
/// per ancestor, for `**/*/**`) is repeated by the sandbox's selection.
#[test]
fn globs_reply_with_the_entries_they_reach() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadOnly);
    let paths = |table: &mut MountTable, parts: &[&str]| -> Vec<String> {
        let reply = scan_entries(table, glob("/mnt", parts)).unwrap();
        reply.into_iter().map(|entry| entry.path).collect()
    };
    assert_eq!(
        paths(&mut table, &["**", "*.py"]),
        ["", "b.py", "sub", "sub/deep", "sub/deep/d.py"]
    );
    assert_eq!(paths(&mut table, &["*", "*.txt"]), ["", "sub", "sub/c.txt"]);
    let amplifying = ["**", "*", "**"];
    // the root's files are not directories, so `*` has no use for them
    assert_eq!(
        paths(&mut table, &amplifying),
        ["", "sub", "sub/c.txt", "sub/deep", "sub/deep/d.py"]
    );
    let matches = scan(&mut table, glob("/mnt", &amplifying)).unwrap();
    assert_eq!(
        matches,
        entries(&[
            ("sub/", 'm'),
            ("sub/c.txt", 'm'),
            ("sub/deep", 'm'),
            ("sub/deep/", 'm'),
            ("sub/deep/d.py", 'm'),
            ("sub/deep/d.py", 'm'),
        ])
    );
}

/// `**/..` repeated has a route to every directory from every one below it,
/// at every repeat. The mount reads each directory once all the same, in
/// every mode, and replies with the tree alone.
#[test]
fn repeated_recursive_parts_read_each_directory_once() {
    let dir = TempDir::new().unwrap();
    for chain in 0..40 {
        fs::create_dir_all(dir.path().join(format!("c{chain}")).join(["d"; 60].join("/"))).unwrap();
    }
    let parts = [["**", ".."]; 31].concat();
    for mode in all_modes() {
        let mut table = mount(&dir, mode);
        let reply = scan_entries(&mut table, glob("/mnt", &parts)).unwrap();
        assert_eq!(reply.len(), 1 + 40 * 61);
    }
}

#[test]
fn dot_dot_in_a_pattern_stays_below_the_scan_root() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadWrite);
    let reply = scan(&mut table, glob("/mnt/sub", &["..", "*"])).unwrap();
    assert_eq!(reply, entries(&[]));
    let reply = scan(&mut table, glob("/mnt/sub", &["*", "..", "..", "..", "*"])).unwrap();
    assert_eq!(reply, entries(&[]));
    let reply = scan(&mut table, glob("/mnt/sub", &["*", "..", "*"])).unwrap();
    assert_eq!(reply, entries(&[("c.txt", 'm'), ("deep", 'm')]));
}

#[test]
fn scans_outside_every_mount_are_not_handled() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadWrite);
    let call = OsFunctionCall::Scan(ScanArgs::listing("/mnt/..".into(), None, false));
    assert!(matches!(table.handle_os_call(call), MountCallOutcome::NotHandled(_)));
}

#[test]
fn overlay_writes_are_scanned() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::OverlayMemory(OverlayState::new()));
    let write = OsFunctionCall::WriteText(PathStringDataArgs {
        path: "/mnt/sub/new.txt".into(),
        data: "new".to_owned(),
    });
    assert!(matches!(table.handle_os_call(write), MountCallOutcome::Handled(Ok(_))));
    let unlink = OsFunctionCall::Unlink("/mnt/a.txt".into());
    assert!(matches!(table.handle_os_call(unlink), MountCallOutcome::Handled(Ok(_))));
    let reply = scan(&mut table, glob("/mnt", &["**", "*.txt"])).unwrap();
    assert_eq!(reply, entries(&[("sub/c.txt", 'm'), ("sub/new.txt", 'm')]));
    // nothing reached the real directory
    assert!(!dir.path().join("sub/new.txt").exists());
}

#[test]
fn symlinks_are_described_and_followed_only_on_request() {
    if !symlinks_supported() {
        return;
    }
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    let dir = create_tree();
    symlink_dir("sub", dir.path().join("linkdir"));
    symlink_file("a.txt", dir.path().join("linkfile"));
    symlink_file("missing", dir.path().join("dangling"));
    symlink_dir(outside.path(), dir.path().join("escape"));
    let mut table = mount(&dir, MountMode::ReadWrite);

    // links are described from inside the mount; one leaving it, or dangling, is hidden
    let top = scan(&mut table, ScanArgs::listing("/mnt".into(), Some(1), false)).unwrap();
    assert_eq!(
        top,
        entries(&[
            ("", 'd'),
            ("a.txt", 'f'),
            ("b.py", 'f'),
            ("linkdir", 'D'),
            ("linkfile", 'F'),
            ("sub", 'd'),
        ])
    );

    let walked = scan(&mut table, ScanArgs::listing("/mnt".into(), None, false)).unwrap();
    assert!(!walked.iter().any(|(path, _)| path.starts_with("linkdir/")));
    let followed = scan(&mut table, ScanArgs::listing("/mnt".into(), None, true)).unwrap();
    assert!(followed.contains(&("linkdir/deep/d.py".to_owned(), 'f')));
    assert!(!followed.iter().any(|(path, _)| path.contains("secret")));

    // `**` does not descend a symlinked directory, but `*` may match one and descend
    let recursive = scan(&mut table, glob("/mnt", &["**", "*.py"])).unwrap();
    assert!(!recursive.iter().any(|(path, _)| path.starts_with("linkdir/")));
    let wildcard = scan(&mut table, glob("/mnt", &["*", "c.txt"])).unwrap();
    assert!(wildcard.contains(&("linkdir/c.txt".to_owned(), 'm')));
    let followed_glob = scan(
        &mut table,
        ScanArgs::glob("/mnt".into(), vec!["**".to_owned(), "*.py".to_owned()], None, true),
    )
    .unwrap();
    assert!(followed_glob.contains(&("linkdir/deep/d.py".to_owned(), 'm')));

    // a literal pattern looks the name up, and finds hidden links as hidden as a listing does
    for name in ["escape", "dangling"] {
        let reply = scan(&mut table, glob("/mnt", &["*", "..", name])).unwrap();
        assert!(!reply.iter().any(|(path, _)| path == name), "{name} leaked: {reply:?}");
    }

    // `OverlayMemory` refuses links: a listing shows an in-mount one as a link
    // and nothing more, and a literal lookup finds nothing, as `exists()` would
    let mut overlay = mount(&dir, MountMode::OverlayMemory(OverlayState::new()));
    let top = scan(&mut overlay, ScanArgs::listing("/mnt".into(), Some(1), false)).unwrap();
    assert_eq!(
        top,
        entries(&[
            ("", 'd'),
            ("a.txt", 'f'),
            ("b.py", 'f'),
            ("linkdir", 'l'),
            ("linkfile", 'l'),
            ("sub", 'd'),
        ])
    );
    let err = scan(&mut overlay, ScanArgs::listing("/mnt/linkfile".into(), Some(0), false)).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::FileNotFoundError);
    // nor is a literal path through a linked directory, which a direct mount follows
    let through_link = glob("/mnt", &["linkdir", "c.txt"]);
    assert_eq!(scan(&mut overlay, through_link.clone()).unwrap(), entries(&[]));
    assert_eq!(
        scan(&mut table, through_link).unwrap(),
        entries(&[("linkdir/c.txt", 'm')])
    );
}

/// A root the mount cannot list fails the scan, as CPython's `scandir` would;
/// one below the root reads as empty, so a walk skips it.
#[test]
#[cfg(unix)]
fn unreadable_root_raises_and_unreadable_subdirectory_reads_as_empty() {
    let dir = create_tree();
    let locked = dir.path().join("sub/deep");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Running as root, permissions are not enforced and there is nothing to test.
    let enforced = fs::read_dir(&locked).is_err();
    let outcome = enforced.then(|| {
        let mut table = mount(&dir, MountMode::ReadOnly);
        let root = scan(&mut table, ScanArgs::listing("/mnt/sub/deep".into(), None, false));
        let below = scan(&mut table, ScanArgs::listing("/mnt/sub".into(), None, false));
        (root, below)
    });
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let Some((root, below)) = outcome else {
        return;
    };
    let exc = root.unwrap_err().into_exception();
    assert_eq!(exc.exc_type(), ExcType::PermissionError);
    assert_eq!(below.unwrap(), entries(&[("", 'd'), ("c.txt", 'f'), ("deep", 'd')]));
}

/// Names path policy refuses (a drive or a `\\`, which only Unix can create)
/// are listed but described as a lookup of them would be: as nothing.
#[test]
#[cfg(unix)]
fn names_path_policy_refuses_are_listed_as_nothing() {
    let dir = create_tree();
    fs::write(dir.path().join("a\\b"), "x").unwrap();
    fs::create_dir(dir.path().join("C:")).unwrap();
    fs::write(dir.path().join("C:/e.txt"), "e").unwrap();
    for mode in all_modes() {
        let mut table = mount(&dir, mode);
        let tree = scan(&mut table, ScanArgs::listing("/mnt".into(), Some(1), false)).unwrap();
        assert_eq!(
            tree,
            entries(&[
                ("", 'd'),
                ("C:", '?'),
                ("a.txt", 'f'),
                ("a\\b", '?'),
                ("b.py", 'f'),
                ("sub", 'd'),
            ])
        );
    }
}

/// A name that is not UTF-8 is left out of a scan, so it cannot shadow a real
/// entry its lossy spelling would collide with.
#[test]
#[cfg(target_os = "linux")]
fn non_utf8_names_are_left_out() {
    let dir = create_tree();
    fs::create_dir(dir.path().join(OsStr::from_bytes(b"\xff"))).unwrap();
    fs::write(dir.path().join("\u{fffd}"), "x").unwrap();
    for mode in all_modes() {
        let mut table = mount(&dir, mode);
        let tree = scan(&mut table, ScanArgs::listing("/mnt".into(), Some(1), false)).unwrap();
        assert_eq!(
            tree,
            entries(&[
                ("", 'd'),
                ("a.txt", 'f'),
                ("b.py", 'f'),
                ("sub", 'd'),
                ("\u{fffd}", 'f'),
            ])
        );
    }
}

#[test]
fn reply_is_charged_to_the_mount_memory_limit() {
    let dir = create_tree();
    for i in 0..64 {
        fs::write(dir.path().join(format!("file{i:03}.txt")), "").unwrap();
    }
    let mount = Mount::new("/mnt", dir.path(), MountMode::ReadOnly, None)
        .unwrap()
        .with_memory_usage_limit(2_000);
    let mut table = MountTable::new();
    table.push_mount(mount).unwrap();
    let err = scan(&mut table, ScanArgs::listing("/mnt".into(), None, false)).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::MemoryError);
}

/// A glob holds one node per path it reaches, charged to the mount budget
/// with the entries it reads, so a pattern returning to the same directories
/// at every part costs what its single-part form costs.
#[test]
fn a_glob_holds_no_more_than_the_paths_it_reaches() {
    let dir = TempDir::new().unwrap();
    for i in 0..500 {
        fs::create_dir(dir.path().join(format!("{i:0200}"))).unwrap();
    }
    let mount = Mount::new("/mnt", dir.path(), MountMode::ReadOnly, None)
        .unwrap()
        .with_memory_usage_limit(1_000_000);
    let mut table = MountTable::new();
    table.push_mount(mount).unwrap();
    // reading every entry, and matching them, fits
    assert_eq!(scan(&mut table, glob("/mnt", &["*"])).unwrap().len(), 500);
    assert_eq!(scan(&mut table, glob("/mnt", &["*", "..", "*"])).unwrap().len(), 500);
    let pattern = "*/../".repeat(31) + "*";
    let parts: Vec<&str> = pattern.split('/').collect();
    assert_eq!(scan_entries(&mut table, glob("/mnt", &parts)).unwrap().len(), 501);
    // the budget still bounds the entries read
    let mount = Mount::new("/mnt", dir.path(), MountMode::ReadOnly, None)
        .unwrap()
        .with_memory_usage_limit(100_000);
    let mut table = MountTable::new();
    table.push_mount(mount).unwrap();
    let err = scan_entries(&mut table, glob("/mnt", &["*"])).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::MemoryError);
}

#[test]
fn overlong_patterns_are_refused() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadOnly);
    let parts: Vec<&str> = repeat_n("*", 100).collect();
    let err = scan(&mut table, glob("/mnt", &parts)).unwrap_err();
    let exc = err.into_exception();
    assert_eq!(exc.exc_type(), ExcType::OSError);
    assert_eq!(
        exc.message(),
        Some("[Errno 36] File name too long: '*/*/*/*/*/*/*/*/*/*/…/*/*/*/*/*/*/*/*/*/*'")
    );
    // emptied parts still count as components, so a long tail cannot slip past the limit
    let mut parts: Vec<&str> = repeat_n("", 65).collect();
    parts.push("*");
    let err = scan(&mut table, glob("/mnt", &parts)).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::OSError);
}

/// A scan crossing into a mount nested below its root reads that mount, as
/// single-path lookups of the same paths do, and never the directory it shadows.
#[test]
fn nested_mounts_are_scanned_through_the_table() {
    let dir = create_tree();
    let inner = TempDir::new().unwrap();
    fs::write(inner.path().join("other.txt"), "o").unwrap();
    let mut table = mount(&dir, MountMode::ReadWrite);
    table
        .mount("/mnt/sub", inner.path(), MountMode::ReadOnly, None)
        .unwrap();
    let tree = scan(&mut table, ScanArgs::listing("/mnt".into(), None, false)).unwrap();
    assert_eq!(
        tree,
        entries(&[
            ("", 'd'),
            ("a.txt", 'f'),
            ("b.py", 'f'),
            ("sub", 'd'),
            ("sub/other.txt", 'f'),
        ])
    );
    // literal parts below the nested mount are looked up there too
    let found = scan(&mut table, glob("/mnt", &["*", "other.txt"])).unwrap();
    assert_eq!(found, entries(&[("sub/other.txt", 'm')]));
    let shadowed = scan(&mut table, glob("/mnt", &["*", "c.txt"])).unwrap();
    assert!(!shadowed.iter().any(|(path, _)| path == "sub/c.txt"), "{shadowed:?}");

    // a mount over a parent's file is described by the nested mount, not the parent's listing
    let over_file = TempDir::new().unwrap();
    fs::write(over_file.path().join("x.txt"), "x").unwrap();
    table
        .mount("/mnt/b.py", over_file.path(), MountMode::ReadOnly, None)
        .unwrap();
    let tree = scan(&mut table, ScanArgs::listing("/mnt".into(), None, false)).unwrap();
    assert!(tree.contains(&("b.py".to_owned(), 'd')), "{tree:?}");
    assert!(tree.contains(&("b.py/x.txt".to_owned(), 'f')), "{tree:?}");
}

#[test]
fn a_reply_round_trips_through_its_encoding() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadOnly);
    let MountCallOutcome::Handled(Ok(reply)) = table.handle_os_call(OsFunctionCall::Scan(ScanArgs::listing(
        "/mnt/sub".into(),
        Some(1),
        false,
    ))) else {
        panic!("expected a reply");
    };
    let first = MontyObject::tuple([
        MontyObject::string(String::new()),
        MontyObject::bool(true),
        MontyObject::bool(false),
        MontyObject::bool(false),
    ]);
    assert_eq!(reply.as_ref().type_name(), "list");
    let Ok(ScanReply::Tree(entries)) = parse_scan_reply(&reply) else {
        panic!("a listing replies with the tree");
    };
    assert_eq!(entries.len(), 3);
    let Ok(ScanReply::Tree(entries)) = parse_scan_reply(&MontyObject::list([first])) else {
        panic!("a list of tuples is a tree");
    };
    assert_eq!(entries[0].path, "");
}

#[test]
fn overlay_data_shares_the_scan_budget() {
    let dir = create_tree();
    let mount = Mount::new("/mnt", dir.path(), MountMode::OverlayMemory(OverlayState::new()), None)
        .unwrap()
        .with_memory_usage_limit(4_000);
    let mut table = MountTable::new();
    table.push_mount(mount).unwrap();
    // a listing that fits the whole limit no longer fits beside retained overlay data
    assert!(scan(&mut table, ScanArgs::listing("/mnt".into(), None, false)).is_ok());
    let write = OsFunctionCall::WriteText(PathStringDataArgs {
        path: "/mnt/big.txt".into(),
        data: "x".repeat(3_500),
    });
    assert!(matches!(table.handle_os_call(write), MountCallOutcome::Handled(Ok(_))));
    let err = scan(&mut table, ScanArgs::listing("/mnt".into(), None, false)).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::MemoryError);
}

#[test]
fn huge_pattern_parts_are_refused_without_copying_them() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadOnly);
    let part = "x".repeat(10_000_000);
    let err = scan(&mut table, glob("/mnt", &[&part, "*"])).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::OSError);
    // a part one character past the name limit is refused however its last character is encoded
    let part = "x".repeat(255) + "é";
    let err = scan(&mut table, glob("/mnt", &[&part, "*"])).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::OSError);
    // a `/` inside a part does not hide an over-long name behind a short first piece
    let part = format!("a/{}", "[".repeat(10_000_000));
    let err = scan(&mut table, glob("/mnt", &[&part, "*"])).unwrap_err();
    assert_eq!(err.into_exception().exc_type(), ExcType::OSError);
}

/// Scans `args` under a time limit, returning the exception it raised.
fn scan_within(table: &mut MountTable, args: ScanArgs, limit: Duration) -> Option<MontyException> {
    match table.handle_os_call_within(OsFunctionCall::Scan(args), Some(limit)) {
        MountCallOutcome::Handled(result) => result.err().map(MountError::into_exception),
        MountCallOutcome::NotHandled(_) => panic!("a scan under /mnt must be handled by the mount"),
    }
}

/// A scan polls its time limit as it reads, in every mode: a walk and a glob
/// of 2,400 directories each stop at a limit far below what reading them takes.
#[test]
fn scans_stop_at_their_time_limit() {
    let dir = TempDir::new().unwrap();
    for chain in 0..40 {
        fs::create_dir_all(dir.path().join(format!("c{chain}")).join(["d"; 60].join("/"))).unwrap();
    }
    for mode in all_modes() {
        let mut table = mount(&dir, mode);
        for args in [
            ScanArgs::listing("/mnt".into(), None, false),
            glob("/mnt", &["**", "*"]),
        ] {
            let exc = scan_within(&mut table, args.clone(), Duration::from_micros(200)).unwrap();
            assert_eq!(exc.exc_type(), ExcType::TimeoutError);
            assert_eq!(exc.message(), Some("OS call exceeded its time limit"));
            // the same scan fits a generous limit, and the table is still usable
            assert!(scan_within(&mut table, args, Duration::from_secs(60)).is_none());
        }
    }
}

/// Listing one directory polls the limit as it reads, in every mode, since a
/// single directory can be as large as the host allows.
#[test]
fn a_large_listing_stops_at_its_time_limit() {
    let dir = TempDir::new().unwrap();
    for file in 0..8000 {
        fs::write(dir.path().join(format!("f{file}")), "").unwrap();
    }
    let iterdir = || OsFunctionCall::Iterdir(MontyPath::new("/mnt".to_owned()));
    for mode in all_modes() {
        let mut table = mount(&dir, mode);
        let outcome = table.handle_os_call_within(iterdir(), Some(Duration::from_micros(200)));
        let MountCallOutcome::Handled(Err(err)) = outcome else {
            panic!("the listing must stop at its limit");
        };
        assert!(matches!(err, MountError::TimeLimitExceeded), "got {err:?}");
        let outcome = table.handle_os_call_within(iterdir(), Some(Duration::from_secs(60)));
        assert!(matches!(outcome, MountCallOutcome::Handled(Ok(_))));
    }
}

/// A spent limit refuses a covered call before it does any work, and leaves an
/// uncovered one to the caller's fallback.
#[test]
fn a_zero_time_limit_refuses_only_covered_calls() {
    let dir = create_tree();
    let mut table = mount(&dir, MountMode::ReadOnly);
    let exc = scan_within(&mut table, glob("/mnt", &["*"]), Duration::ZERO).unwrap();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    let read = OsFunctionCall::ReadText(MontyPath::new("/mnt/a.txt".to_owned()));
    let MountCallOutcome::Handled(Err(err)) = table.handle_os_call_within(read, Some(Duration::ZERO)) else {
        panic!("a covered read must be refused");
    };
    assert!(matches!(err, MountError::TimeLimitExceeded));
    let elsewhere = OsFunctionCall::ReadText(MontyPath::new("/elsewhere/a.txt".to_owned()));
    assert!(matches!(
        table.handle_os_call_within(elsewhere, Some(Duration::ZERO)),
        MountCallOutcome::NotHandled(_)
    ));
}

/// Renaming a real directory in an overlay walks its whole subtree, a `stat`
/// per file, so the walk polls the limit too.
#[test]
fn an_overlay_directory_rename_stops_at_its_time_limit() {
    let dir = TempDir::new().unwrap();
    for sub in 0..40 {
        let path = dir.path().join("big").join(format!("d{sub}"));
        fs::create_dir_all(&path).unwrap();
        for file in 0..100 {
            fs::write(path.join(format!("f{file}")), "").unwrap();
        }
    }
    let mut table = mount(&dir, MountMode::OverlayMemory(OverlayState::new()));
    let rename = || {
        OsFunctionCall::Rename(RenameCallArgs {
            src: MontyPath::new("/mnt/big".to_owned()),
            dst: MontyPath::new("/mnt/moved".to_owned()),
        })
    };
    let MountCallOutcome::Handled(result) = table.handle_os_call_within(rename(), Some(Duration::from_micros(200)))
    else {
        panic!("a rename under /mnt must be handled by the mount");
    };
    assert!(matches!(result, Err(MountError::TimeLimitExceeded)));
    // nothing was committed, so the rename still succeeds given time
    assert!(matches!(
        table.handle_os_call_within(rename(), Some(Duration::from_secs(60))),
        MountCallOutcome::Handled(Ok(_))
    ));
}

/// A link leaving its own directory but not the mount is listed through the
/// mount root when its parent's open handle cannot reach the target.
#[test]
fn links_leaving_their_directory_are_followed_within_the_mount() {
    if !symlinks_supported() {
        return;
    }
    let dir = create_tree();
    symlink_dir("../sub/deep", dir.path().join("sub/up"));
    for mode in [MountMode::ReadWrite, MountMode::ReadOnly] {
        let mut table = mount(&dir, mode);
        let walked = scan(&mut table, ScanArgs::listing("/mnt".into(), None, true)).unwrap();
        assert!(walked.contains(&("sub/up".to_owned(), 'D')), "{walked:?}");
        assert!(walked.contains(&("sub/up/d.py".to_owned(), 'f')), "{walked:?}");
        let globbed = scan(&mut table, glob("/mnt", &["*", "*", "d.py"])).unwrap();
        assert_eq!(globbed, entries(&[("sub/deep/d.py", 'm'), ("sub/up/d.py", 'm')]));
    }
}

/// A nested mount point is found by a literal part without being among its
/// parent's children, so the reply marks it and a wildcard that returns to the
/// parent does not match it.
#[test]
fn a_mount_point_its_parent_does_not_list_is_not_matched_by_a_wildcard() {
    let dir = create_tree();
    let inner = TempDir::new().unwrap();
    fs::create_dir(inner.path().join("d")).unwrap();
    let mut table = mount(&dir, MountMode::ReadWrite);
    table
        .mount("/mnt/sub/inner", inner.path(), MountMode::ReadOnly, None)
        .unwrap();
    let pattern = ["*", "inner", "*", "..", "..", "*"];
    let reply = scan_entries(&mut table, glob("/mnt", &pattern)).unwrap();
    let unlisted: Vec<&str> = reply
        .iter()
        .filter(|entry| !entry.listed)
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(unlisted, ["sub/inner"]);
    let matches = scan(&mut table, glob("/mnt", &pattern)).unwrap();
    assert_eq!(matches, entries(&[("sub/c.txt", 'm'), ("sub/deep", 'm')]));
    // the literal part itself still finds it
    let found = scan(&mut table, glob("/mnt", &["*", "inner"])).unwrap();
    assert_eq!(found, entries(&[("sub/inner", 'm')]));
}
