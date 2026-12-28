//! Tests for the glob matching shared by the sandbox and filesystem hosts.
//!
//! Expectations for single segments come from CPython's `fnmatch` (case
//! sensitive) and `re.IGNORECASE` over `fnmatch.translate` (insensitive).

use std::{convert::Infallible, iter::repeat_n};

use monty_types::{
    MontyObject, ScanArgs,
    scan::{
        EntryInfo, GlobSelector, Listing, ScanEntry, ScanReply, ScanSource, ScanTree, SegmentPattern, collect_scan,
        parse_scan_reply, scan_reply, split_literal_prefix,
    },
};

#[test]
fn segment_patterns_match_like_fnmatch() {
    let cases = [
        ("*", "", true),
        ("*", "abc", true),
        ("*", ".hidden", true),
        ("?", "a", true),
        ("?", "", false),
        ("a*b", "ab", true),
        ("a*b", "axxb", true),
        ("a*b", "axxbc", false),
        ("*a*b*", "xxaxxbxx", true),
        ("*a*b", "ab_ab_a", false),
        ("[abc]", "b", true),
        ("[abc]", "d", false),
        ("[!abc]", "d", true),
        ("[!abc]", "a", false),
        ("[a-c]", "b", true),
        ("[a-c]", "d", false),
        ("[a-]", "-", true),
        ("[-a]", "-", true),
        ("[z-a]", "m", false),
        ("[c-az]", "z", true),
        ("[c-az]", "b", false),
        ("[]]", "]", true),
        ("[!]]", "a", true),
        ("[!]", "[!]", true),
        ("[", "[", true),
        ("[a", "[a", true),
        ("a\\b", "a\\b", true),
        ("[\\]", "\\", true),
        ("[a-c-e]", "-", true),
        ("[a-c-e]", "d", false),
        ("[a-c-e]", "e", true),
        ("[!b-a]", "x", true),
        ("[^a]", "^", true),
        ("[^a]", "b", false),
        ("a**b", "axyb", true),
        ("[*]", "*", true),
        ("[?]", "a", false),
        ("é?", "éx", true),
        ("***", "x", true),
    ];
    for (pattern, name, expected) in cases {
        assert_eq!(
            SegmentPattern::new(pattern, true).matches(name),
            expected,
            "{pattern:?} vs {name:?}"
        );
    }
}

#[test]
fn case_insensitive_segments_fold_one_character_at_a_time() {
    let cases = [
        ("A.TXT", "a.txt", true),
        ("[A-C]x", "bX", true),
        ("ß", "SS", false),
        ("Straße", "STRASSE", false),
        ("[!A]", "a", false),
        ("ǅ", "ǆ", true),
        // `re.IGNORECASE` lowercases with Unicode's simple mapping (`İ` → `i`),
        // folds ranges both ways and pairs `ſ` with `s`
        ("[A-Z]", "İ", true),
        ("i", "İ", true),
        ("I", "ı", true),
        ("[A-Z]", "K", true),
        ("k", "K", true),
        ("[a-z]", "ſ", true),
        ("s", "ſ", true),
        ("[A-Z]", "ß", false),
    ];
    for (pattern, name, expected) in cases {
        assert_eq!(
            SegmentPattern::new(pattern, false).matches(name),
            expected,
            "{pattern:?} vs {name:?}"
        );
    }
}

/// Matching never backtracks exponentially, whatever the sandbox sends.
#[test]
fn pathological_segment_patterns_are_linear() {
    let pattern = "*a".repeat(100) + "b";
    let name = "a".repeat(10_000);
    assert!(!SegmentPattern::new(&pattern, true).matches(&name));
}

/// An unterminated `[` makes every later `[` literal without rescanning for a `]`.
#[test]
fn unterminated_brackets_compile_linearly() {
    let pattern = "[".repeat(1_000_000);
    let compiled = SegmentPattern::new(&pattern, true);
    assert!(compiled.matches(&pattern));
    assert!(!compiled.matches("[]"));
    // every `[` after the first unterminated one is literal too
    let compiled = SegmentPattern::new("[a[b", true);
    assert!(compiled.matches("[a[b"));
    assert!(!compiled.matches("ab"));
}

/// Compiling is linear in the parts: only the steps the first part leads to
/// are built, each consuming the parts it covers, so a long literal tail is
/// joined once rather than once per part before it.
#[test]
fn long_literal_tails_compile_once() {
    let mut parts = vec!["**".to_owned()];
    parts.extend(repeat_n("a".to_owned(), 100_000));
    let mut tree = tree(&[("", 'd'), ("a", 'd'), ("a/a", 'f')]);
    for recurse_symlinks in [false, true] {
        let matches = all_matches(&GlobSelector::new(&parts, None, recurse_symlinks), &mut tree);
        assert_eq!(matches, Vec::<String>::new());
    }
    parts.truncate(3);
    let matches = all_matches(&GlobSelector::new(&parts, None, false), &mut tree);
    assert_eq!(matches, ["a/a"]);
}

#[test]
fn literal_prefixes_are_split_off() {
    let parts = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect::<Vec<_>>();
    let pattern = parts(&["src", "pkg", "*.py"]);
    assert_eq!(
        split_literal_prefix(&pattern, None),
        ("src/pkg".to_owned(), &pattern[2..])
    );
    let pattern = parts(&["..", "a", "**", "b"]);
    assert_eq!(split_literal_prefix(&pattern, None), ("../a".to_owned(), &pattern[2..]));
    let pattern = parts(&["sub", ""]);
    assert_eq!(split_literal_prefix(&pattern, None), ("sub/".to_owned(), &pattern[2..]));
    // an explicit `case_sensitive` keeps literals, but not `..`, for listing
    let pattern = parts(&["..", "src", "*.py"]);
    assert_eq!(
        split_literal_prefix(&pattern, Some(true)),
        ("..".to_owned(), &pattern[1..])
    );
}

/// A tree of `(path, kind)`, kind `d`(ir), `f`(ile) or `l`(ink to a directory).
fn tree(items: &[(&str, char)]) -> ScanTree {
    ScanTree::new(
        items
            .iter()
            .map(|(path, kind)| {
                let info = EntryInfo {
                    is_dir: *kind != 'f',
                    is_file: *kind == 'f',
                    is_symlink: *kind == 'l',
                };
                ScanEntry::listed((*path).to_owned(), info)
            })
            .collect(),
    )
}

/// Selects with `selector` from a source that cannot fail.
fn all_matches(selector: &GlobSelector<'_>, source: &mut impl ScanSource<Error = Infallible>) -> Vec<String> {
    let Ok(matches) = selector.select(source);
    matches
}

/// The entries a host replies to a glob of `pattern` over `source` with.
fn host_reply(
    source: &mut impl ScanSource<Error = Infallible>,
    parts: &[String],
    case_sensitive: Option<bool>,
    recurse_symlinks: bool,
) -> Vec<ScanEntry> {
    let args = ScanArgs::glob("".into(), parts.to_vec(), case_sensitive, recurse_symlinks);
    let Ok(reply) = collect_scan(&args, source);
    match reply {
        Some(ScanReply::Tree(entries)) => entries,
        other => panic!("expected a tree, got {other:?}"),
    }
}

/// Splits a `/`-separated pattern into its parts.
fn parts(pattern: &str) -> Vec<String> {
    pattern.split('/').map(str::to_owned).collect()
}

/// Globs `pattern` over `tree`, sorted.
fn select(tree: &mut ScanTree, pattern: &str, recurse_symlinks: bool) -> Vec<String> {
    let parts: Vec<String> = pattern.split('/').map(str::to_owned).collect();
    let mut matches = all_matches(&GlobSelector::new(&parts, None, recurse_symlinks), tree);
    matches.sort();
    matches
}

#[test]
fn selector_follows_cpython_semantics() {
    let mut tree = tree(&[
        ("", 'd'),
        ("a.py", 'f'),
        (".hidden.py", 'f'),
        ("pkg", 'd'),
        ("pkg/b.py", 'f'),
        ("pkg/sub", 'd'),
        ("pkg/sub/c.py", 'f'),
        ("link", 'l'),
        ("link/b.py", 'f'),
    ]);
    assert_eq!(select(&mut tree, "*.py", false), [".hidden.py", "a.py"]);
    assert_eq!(
        select(&mut tree, "**/*.py", false),
        [".hidden.py", "a.py", "pkg/b.py", "pkg/sub/c.py"]
    );
    assert_eq!(select(&mut tree, "*/b.py", false), ["link/b.py", "pkg/b.py"]);
    assert_eq!(select(&mut tree, "**/", false), ["", "pkg/", "pkg/sub/"]);
    assert_eq!(select(&mut tree, "**/", true), ["", "link/", "pkg/", "pkg/sub/"]);
    assert_eq!(select(&mut tree, "**/b.py", true), ["link/b.py", "pkg/b.py"]);
    assert_eq!(select(&mut tree, "pkg/**/*.py", true), ["pkg/b.py", "pkg/sub/c.py"]);
    assert_eq!(select(&mut tree, "pkg/../a.py", false), ["a.py"]);
    assert_eq!(select(&mut tree, "*/../a.py", false), ["a.py"]);
    assert_eq!(select(&mut tree, "*/..", false), [""]);
    assert_eq!(select(&mut tree, "*/../..", false), Vec::<String>::new());
    assert_eq!(select(&mut tree, "a.py/", false), Vec::<String>::new());
}

/// A source that counts its listings, to show repeated pattern states read
/// once, and the entries examined (its third field).
struct Counting(ScanTree, usize, usize);

impl ScanSource for Counting {
    type Error = Infallible;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, Infallible> {
        self.1 += 1;
        self.0.list(dir)
    }

    fn lookup(&mut self, path: &str) -> Result<Option<EntryInfo>, Infallible> {
        self.0.lookup(path)
    }

    fn visit(&mut self) -> Result<(), Infallible> {
        self.2 += 1;
        Ok(())
    }

    fn charge(&mut self, _bytes: usize) -> Result<(), Infallible> {
        Ok(())
    }
}

#[test]
fn repeated_pattern_states_are_visited_once() {
    let mut source = Counting(tree(&[("", 'd'), ("a", 'd'), ("a/b", 'd'), ("a/b/c", 'f')]), 0, 0);
    let parts: Vec<String> = "*/**/*/**".split('/').map(str::to_owned).collect();
    let matches = all_matches(&GlobSelector::new(&parts, None, false), &mut source);
    assert_eq!(matches, ["a/b/c", "a/b/"]);
    assert!(source.1 < 20, "listed {} times", source.1);
}

/// States are normalized, so routes through `..` collapse into one directory
/// whether a host or the sandbox selects.
#[test]
fn dot_dot_routes_collapse() {
    let names: Vec<String> = (0..3).map(|i| format!("{i:032}")).collect();
    let mut entries = vec![(String::new(), 'd')];
    entries.extend(names.iter().map(|name| (name.clone(), 'd')));
    let entries: Vec<(&str, char)> = entries.iter().map(|(path, kind)| (path.as_str(), *kind)).collect();
    let mut source = Counting(tree(&entries), 0, 0);
    let pattern = "*/../".repeat(13) + "*";
    let parts: Vec<String> = pattern.split('/').map(str::to_owned).collect();
    all_matches(&GlobSelector::new(&parts, None, false), &mut source);
    assert!(source.1 < 100, "listed {} times", source.1);
    // CPython would spell out every route and yield 3^14 matches
    source.1 = 0;
    let mut matches = all_matches(&GlobSelector::new(&parts, None, false), &mut source);
    matches.sort();
    assert_eq!(matches, names);
    assert!(source.1 < 100, "listed {} times", source.1);
}

/// A source that totals what a scan charges it and fails past `cap` bytes.
struct Charging {
    tree: ScanTree,
    charged: usize,
    cap: usize,
}

impl ScanSource for Charging {
    type Error = usize;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, usize> {
        let Ok(listing) = self.tree.list(dir);
        Ok(listing)
    }

    fn lookup(&mut self, path: &str) -> Result<Option<EntryInfo>, usize> {
        let Ok(info) = self.tree.lookup(path);
        Ok(info)
    }

    fn visit(&mut self) -> Result<(), usize> {
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<(), usize> {
        self.charged += bytes;
        if self.charged > self.cap {
            Err(self.charged)
        } else {
            Ok(())
        }
    }
}

/// The selector charges each state it queues, so a pattern holding one per
/// entry for every wildcard part pays for each, and a cap stops it. A host
/// reading for the same pattern holds one node per path, whatever the pattern.
#[test]
fn selector_states_are_charged_and_host_nodes_do_not_multiply() {
    let names: Vec<String> = (0..50).map(|i| format!("{i:0200}")).collect();
    let mut entries = vec![(String::new(), 'd')];
    entries.extend(names.iter().map(|name| (name.clone(), 'd')));
    let entries: Vec<(&str, char)> = entries.iter().map(|(path, kind)| (path.as_str(), *kind)).collect();
    let source = |cap: usize| Charging {
        tree: tree(&entries),
        charged: 0,
        cap,
    };
    let selected = |pattern: &str, cap: usize| {
        let mut source = source(cap);
        GlobSelector::new(&parts(pattern), None, false)
            .select(&mut source)
            .map(|_| source.charged)
    };
    let read = |pattern: &str| {
        let mut source = source(usize::MAX);
        let args = ScanArgs::glob("".into(), parts(pattern), None, false);
        collect_scan(&args, &mut source).map(|_| source.charged).unwrap()
    };
    let crafted_pattern = "*/../".repeat(31) + "*";
    let single = selected("*", usize::MAX).unwrap();
    let crafted = selected(&crafted_pattern, usize::MAX).unwrap();
    // each of the 31 wildcards with more parts to come queues a state per entry
    assert!(crafted > 31 * 50 * 200, "charged {crafted}");
    assert!(single < 50 * 2 * 200, "charged {single}");
    assert!(selected(&crafted_pattern, crafted / 2).is_err());
    // the host's nodes are the 50 directories either way
    assert_eq!(read(&crafted_pattern), read("*"));
}

/// Following symlinks, a merged trailing `**` needs a segment, as CPython's `.*` after `/` does.
#[test]
fn followed_recursive_tail_matches_like_cpython() {
    let mut tree = tree(&[("", 'd'), ("a", 'd'), ("a/b", 'd'), ("a/b/f", 'f')]);
    assert_eq!(select(&mut tree, "**/a/**", true), ["a/b", "a/b/f"]);
    assert_eq!(select(&mut tree, "**/a/**", false), ["a/", "a/b", "a/b/f"]);
}

/// A host replies to a glob with the entries its pattern can reach, sorted by
/// path, and leaves out what no part of the pattern would keep.
#[test]
fn collect_scan_replies_with_the_entries_a_pattern_reaches() {
    let mut source = tree(&[
        ("", 'd'),
        ("b", 'd'),
        ("b/x.py", 'f'),
        ("a", 'd'),
        ("a/y.py", 'f'),
        ("a/z.txt", 'f'),
        ("a/c", 'd'),
        ("a/c/w.py", 'f'),
    ]);
    let paths = |source: &mut ScanTree, pattern: &str| -> Vec<String> {
        host_reply(source, &parts(pattern), None, false)
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    };
    // every directory `**` walks, and the files `*.py` matches
    assert_eq!(
        paths(&mut source, "**/*.py"),
        ["", "a", "a/c", "a/c/w.py", "a/y.py", "b", "b/x.py"]
    );
    assert_eq!(paths(&mut source, "*/*.txt"), ["", "a", "a/z.txt", "b"]);
    // a literal is looked up, not listed, and a missing one is left out
    assert_eq!(paths(&mut source, "a/y.py"), ["", "a/y.py"]);
    assert_eq!(paths(&mut source, "a/nope"), [""]);
    assert_eq!(paths(&mut source, "**/*/**").len(), 8);
}

/// A tree of `chains` directories, each the top of a chain `depth` deep.
fn chains(chains: usize, depth: usize) -> ScanTree {
    let mut entries = vec![(String::new(), 'd')];
    for chain in 0..chains {
        let mut path = format!("c{chain}");
        entries.push((path.clone(), 'd'));
        for _ in 0..depth {
            path.push_str("/d");
            entries.push((path.clone(), 'd'));
        }
    }
    let entries: Vec<(&str, char)> = entries.iter().map(|(path, kind)| (path.as_str(), *kind)).collect();
    tree(&entries)
}

/// The host lists each directory once and examines each entry at most once
/// per pattern part, however many routes a pattern has to a directory:
/// `**/..` repeated reaches every directory from every one below it.
#[test]
fn host_work_is_linear_in_the_entries_read() {
    let directories = 1 + 20 * 31;
    for repeats in [1, 8, 31] {
        let pattern = parts(&["**/.."; 31][..repeats].join("/"));
        let mut source = Counting(chains(20, 30), 0, 0);
        let reply = host_reply(&mut source, &pattern, None, false);
        // every directory but the deepest of each chain is some directory's parent
        assert_eq!(reply.len(), directories);
        assert_eq!(source.1, directories, "{repeats} repeats listed {} times", source.1);
        // only the `**` parts list, and each sees an entry once
        assert!(
            source.2 <= repeats * directories,
            "{repeats} repeats examined {}",
            source.2
        );
    }
}

/// A pattern too long for the reader to track falls back to the walk its
/// `max_depth` and `follow_symlinks` describe, not to an unbounded one.
#[test]
fn overlong_patterns_walk_no_deeper_than_they_can_match() {
    let mut source = chains(1, 200);
    let pattern: Vec<String> = repeat_n("*".to_owned(), 130).collect();
    let reply = host_reply(&mut source, &pattern, None, false);
    assert_eq!(reply.len(), 131);
}

/// A source that finds a path whatever its case, as a case-insensitive
/// filesystem does, while listing names as they are stored (all lower case).
struct Folding(ScanTree);

impl ScanSource for Folding {
    type Error = Infallible;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, Infallible> {
        self.0.list(&dir.to_lowercase())
    }

    fn lookup(&mut self, path: &str) -> Result<Option<EntryInfo>, Infallible> {
        self.0.lookup(&path.to_lowercase())
    }

    fn visit(&mut self) -> Result<(), Infallible> {
        Ok(())
    }

    fn charge(&mut self, _bytes: usize) -> Result<(), Infallible> {
        Ok(())
    }
}

/// An entry a host only looked up answers a literal part but is not among its
/// parent's children, so a wildcard over the parent does not find it.
#[test]
fn unlisted_entries_are_looked_up_but_not_listed() {
    let dir = EntryInfo {
        is_dir: true,
        is_file: false,
        is_symlink: false,
    };
    let entries = vec![
        ScanEntry::listed(String::new(), dir),
        ScanEntry::listed("a".to_owned(), dir),
        ScanEntry {
            path: "A".to_owned(),
            info: dir,
            listed: false,
        },
        ScanEntry::listed("A/x".to_owned(), dir),
    ];
    let select = |pattern: &str| {
        let parts = parts(pattern);
        // only the default case sensitivity looks literal parts up
        all_matches(
            &GlobSelector::new(&parts, None, false),
            &mut ScanTree::new(entries.clone()),
        )
    };
    assert_eq!(select("*"), ["a"]);
    assert_eq!(select("A/*"), ["A/x"]);
    assert_eq!(select("A/../*"), ["a"]);
    // the flag is a fifth tuple item, present only when false
    let reply = scan_reply(entries.clone());
    assert_eq!(parse_scan_reply(&reply), Ok(ScanReply::Tree(entries)));
    let tuple = |listed: Option<bool>| {
        let flags = [true, false, false].into_iter().chain(listed).map(MontyObject::bool);
        MontyObject::list([MontyObject::tuple(
            [MontyObject::string("A".to_owned())].into_iter().chain(flags),
        )])
    };
    let listed = |reply: MontyObject| match parse_scan_reply(&reply) {
        Ok(ScanReply::Tree(entries)) => entries[0].listed,
        other => panic!("expected a tree, got {other:?}"),
    };
    assert!(listed(tuple(None)), "four items are a listed entry");
    assert!(listed(tuple(Some(true))), "a true fifth item is a listed entry");
    assert!(!listed(tuple(Some(false))), "a false fifth item is an unlisted entry");

    // a host whose lookups fold case marks what only a lookup found
    let mut source = Folding(tree(&[("", 'd'), ("a", 'd'), ("a/x", 'f')]));
    let reply = host_reply(&mut source, &parts("A/*"), None, false);
    let unlisted: Vec<&str> = reply.iter().filter(|e| !e.listed).map(|e| e.path.as_str()).collect();
    assert_eq!(unlisted, ["A"]);
}

/// Selecting from a host's reply gives exactly what selecting from the whole
/// tree gives, in the same order and with the same repeats, for every pattern
/// of up to four parts over a tree with symlinked directories, read through
/// lookups that find names their directory does not list.
#[test]
fn selecting_from_a_host_reply_matches_selecting_from_the_tree() {
    let items = [
        ("", 'd'),
        ("c.py", 'f'),
        ("a", 'd'),
        ("a/z.txt", 'f'),
        ("a/b", 'd'),
        ("a/b/x.py", 'f'),
        ("a/b/c", 'd'),
        ("a/b/c/y.py", 'f'),
        ("a/link", 'l'),
        ("a/link/a", 'd'),
        ("a/link/a/q.py", 'f'),
        ("b", 'd'),
        ("b/a", 'd'),
        ("b/a/w.py", 'f'),
        ("link", 'l'),
        ("link/b", 'd'),
        ("link/b/x.py", 'f'),
    ];
    let alphabet = ["**", "*", "..", ".", "", "a", "A", "b", "c", "a*", "*.py"];
    let mut patterns: Vec<Vec<String>> = vec![Vec::new()];
    let mut checked = 0;
    for _ in 0..4 {
        patterns = patterns
            .iter()
            .flat_map(|pattern| {
                alphabet.iter().map(move |part| {
                    let mut longer = pattern.clone();
                    longer.push((*part).to_owned());
                    longer
                })
            })
            .collect();
        for pattern in &patterns {
            for case_sensitive in [None, Some(true), Some(false)] {
                for recurse_symlinks in [false, true] {
                    let selector = GlobSelector::new(pattern, case_sensitive, recurse_symlinks);
                    let expected = all_matches(&selector, &mut Folding(tree(&items)));
                    let reply = host_reply(&mut Folding(tree(&items)), pattern, case_sensitive, recurse_symlinks);
                    let selected = all_matches(&selector, &mut ScanTree::new(reply));
                    assert_eq!(
                        selected, expected,
                        "{pattern:?} case_sensitive={case_sensitive:?} recurse_symlinks={recurse_symlinks}"
                    );
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 6 * (11 + 121 + 1331 + 14_641));
}

/// Matches round-trip through their encoding, normalized but keeping a
/// directory's trailing `/`; one that leaves the scan root is refused.
#[test]
fn matches_replies_round_trip_and_stay_below_the_root() {
    let reply = ScanReply::Matches(vec!["a/".to_owned(), "a/./b".to_owned(), String::new()]);
    assert_eq!(
        parse_scan_reply(&reply.into_object()),
        Ok(ScanReply::Matches(vec![
            "a/".to_owned(),
            "a/b".to_owned(),
            String::new()
        ]))
    );
    for path in ["/etc", "../x", "a/../../x"] {
        let reply = ScanReply::Matches(vec![path.to_owned()]).into_object();
        assert_eq!(
            parse_scan_reply(&reply),
            Err(format!("glob match {path:?} is not relative to the scan root"))
        );
    }
    let other = MontyObject::dict([(MontyObject::string("entries".to_owned()), MontyObject::list([]))]);
    assert_eq!(
        parse_scan_reply(&other),
        Err("expected {'matches': [path, ...]}, got a different dict".to_owned())
    );
}
