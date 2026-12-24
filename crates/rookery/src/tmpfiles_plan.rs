//! What `systemd-tmpfiles` would do with a `tmpfiles.d(5)` configuration: the lines read, the merge
//! rules, and the order and the selection of `--create`, `--remove` and `--boot`. Nothing here touches
//! the file system; [`crate::tmpfiles_apply`] carries the plan out.
//!
//! The merge rules were measured against systemd 262 (`tests/tmpfiles/*.fixture`, recorded from
//! `systemd-tmpfiles --root=`) and read from its `tmpfiles.c`:
//!
//! - A line with `!` is read only with `--boot`, before anything else is decided.
//! - Paths are simplified when read (`//`, `/./` and a trailing `/` go), so `/v/x/` and `/v/x` are one
//!   path. Of several lines for one path, the first (in file order, files by name) is used and the
//!   rest are ignored with a warning, unless a line says the same again (that is not a conflict, and
//!   is dropped without a warning). `z` and `Z` lines are the exception: each one applies.
//! - Paths are not sorted: they are processed in the order of their first line. A path whose parent
//!   (the closest path above it that has a line) has a line is processed after that parent when
//!   creating, and before it when removing. For one path, the lines that make it come first, then the
//!   `Z` lines, then the `z` lines, each in file order.
//! - With both `--create` and `--remove`, everything is removed first and then everything is created,
//!   so `D /dir` followed by `f /dir/file` leaves the file, and so does `f /dir/file` followed by
//!   `D /dir`.
//! - A line that can't be read is skipped with a warning and the rest carries on.
//!
//! Only `d D f F L r R z Z` (with `+`, `!` and `-`) are understood; any other line is skipped with a
//! warning, and so is a glob, a specifier other than `%%`, or a mode other than octal. Specifiers are
//! expanded where systemd expands them: in the path, and in the argument of `f`, `F` and `L` (so a
//! link's target and a file's content). User, group and age columns are ignored: the one user of the
//! guest owns everything, as in [`crate::tmpfiles::without_ownership`].

use std::collections::HashMap;

use crate::tmpfiles::field_spans;

/// The line types understood.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `d`: a directory, made with its parents.
    Dir,
    /// `D`: like `d`, and `--remove` empties it.
    CleanDir,
    /// `f`: a file, written with the argument only when it is made; `F` is `f+`.
    File,
    /// `L`: a symbolic link; with `+` it replaces what is there.
    Link,
    /// `r`: remove a file or an empty directory.
    Remove,
    /// `R`: remove recursively.
    RemoveAll,
    /// `z`: set the mode of what exists.
    Mode,
    /// `Z`: set the mode of what exists, and of everything below it.
    ModeAll,
}

impl Kind {
    fn from_char(c: char) -> Option<Kind> {
        Some(match c {
            'd' => Kind::Dir,
            'D' => Kind::CleanDir,
            'f' | 'F' => Kind::File,
            'L' => Kind::Link,
            'r' => Kind::Remove,
            'R' => Kind::RemoveAll,
            'z' => Kind::Mode,
            'Z' => Kind::ModeAll,
            _ => return None,
        })
    }

    /// Lines that don't make a path, so they can follow the one that does.
    fn adjusts(self) -> bool {
        matches!(self, Kind::Mode | Kind::ModeAll)
    }

    fn removes(self) -> bool {
        matches!(self, Kind::CleanDir | Kind::Remove | Kind::RemoveAll)
    }

    fn creates(self) -> bool {
        !matches!(self, Kind::Remove | Kind::RemoveAll)
    }
}

/// One line of configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub kind: Kind,
    /// `+`: `f` truncates and `L` replaces.
    pub force: bool,
    /// `!`: only with `--boot`.
    pub boot_only: bool,
    /// `-`: a failure is not reported.
    pub quiet: bool,
    /// Absolute, in the guest.
    pub path: String,
    pub mode: Option<u32>,
    pub argument: Option<String>,
    /// `<file>:<line>`, for warnings.
    pub origin: String,
}

/// What to do, as the command line of `systemd-tmpfiles` says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub create: bool,
    pub remove: bool,
    pub boot: bool,
}

/// One step of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Create(Item),
    Remove(Item),
}

/// The lines of `text` (named `origin` in warnings) and a warning for each that was skipped.
pub fn parse(text: &str, origin: &str) -> (Vec<Item>, Vec<String>) {
    let (mut items, mut warnings) = (Vec::new(), Vec::new());
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        let at = format!("{origin}:{}", i + 1);
        match parse_line(line, &at) {
            Ok(item) => items.push(item),
            Err(why) => warnings.push(format!("{at}: {why}")),
        }
    }
    (items, warnings)
}

fn parse_line(line: &str, at: &str) -> Result<Item, String> {
    let spans = field_spans(line, 6);
    let field = |n: usize| spans.get(n).map(|r| &line[r.clone()]).filter(|f| *f != "-");
    let ty = field(0).ok_or("no type")?;
    let mut chars = ty.chars();
    let letter = chars.next().ok_or("no type")?;
    let kind =
        Kind::from_char(letter).ok_or_else(|| format!("type '{letter}' is not supported"))?;
    let mut item = Item {
        kind: if letter == 'F' { Kind::File } else { kind },
        force: letter == 'F',
        boot_only: false,
        quiet: false,
        path: String::new(),
        mode: None,
        argument: None,
        origin: at.to_string(),
    };
    for m in chars {
        match m {
            '+' => item.force = true,
            '!' => item.boot_only = true,
            '-' => item.quiet = true,
            other => return Err(format!("modifier '{other}' is not supported")),
        }
    }
    let path = unquote(field(1).ok_or("no path")?)?;
    if path.contains(['*', '?', '[']) {
        return Err(format!("path '{path}' is a glob, which is not supported"));
    }
    item.path = simplify(&specifiers(&path)?);
    if !item.path.starts_with('/') {
        return Err(format!("path '{}' is not absolute", item.path));
    }
    if let Some(m) = field(2) {
        let m = unquote(m)?;
        // Octal digits only: `from_str_radix` would accept a leading `+`, which systemd refuses.
        item.mode = Some(
            Some(&m)
                .filter(|m| !m.is_empty() && m.bytes().all(|b| (b'0'..=b'7').contains(&b)))
                .and_then(|m| u32::from_str_radix(m, 8).ok())
                .filter(|m| *m <= 0o7777)
                .ok_or_else(|| format!("invalid mode '{m}'"))?,
        );
    }
    // The argument is the rest of the line, after the age, as it is written: quotes are not taken
    // off it, as systemd leaves them. Only `f`, `F` and `L` have one that is used, and it is where
    // systemd expands specifiers.
    if let Some(end) = spans.get(5).map(|r| r.end) {
        let rest = line[end..].trim();
        if !rest.is_empty() && rest != "-" {
            let rest = unescape(rest)?;
            item.argument = Some(if matches!(item.kind, Kind::File | Kind::Link) {
                specifiers(&rest)?
            } else {
                rest
            });
        }
    }
    Ok(item)
}

/// `path` with repeated and trailing slashes and `.` components removed, as `path_simplify()` does;
/// `..` is left alone.
fn simplify(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    match (path.starts_with('/'), parts.is_empty()) {
        (true, true) => "/".into(),
        (true, false) => format!("/{}", parts.join("/")),
        (false, _) => parts.join("/"),
    }
}

/// `%%` is the only specifier understood; any other is an error, as an unknown one is in systemd.
fn specifiers(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
        } else if chars.next() == Some('%') {
            out.push('%');
        } else {
            return Err(format!("specifier in '{s}' is not supported"));
        }
    }
    Ok(out)
}

/// A field with its quotes taken off and its C escapes (`\n`, `\t`, `\\`, `\"`, `\'`, `\ `) resolved.
fn unquote(s: &str) -> Result<String, String> {
    unescape_with(s, true)
}

/// `s` with its C escapes resolved and its quotes left as they are.
fn unescape(s: &str) -> Result<String, String> {
    unescape_with(s, false)
}

fn unescape_with(s: &str, quotes: bool) -> Result<String, String> {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\\') => out.push(match chars.next().ok_or("a trailing backslash")? {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                e @ ('\\' | '"' | '\'' | ' ') => e,
                e => return Err(format!("unknown escape '\\{e}'")),
            }),
            (None, '"' | '\'') if quotes => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            _ => out.push(c),
        }
    }
    if quote.is_some() {
        return Err("an unterminated quote".into());
    }
    Ok(out)
}

/// The lines for one path.
struct Group<'a> {
    path: &'a str,
    items: Vec<&'a Item>,
    /// The closest path above this one that has a line.
    parent: Option<usize>,
    children: Vec<usize>,
}

/// Whether `new` can follow `old` for one path: lines that only adjust (`z`, `Z`) always can, and
/// two lines that make the path must say the same.
fn compatible(old: &Item, new: &Item) -> bool {
    old.kind.adjusts() || new.kind.adjusts() || same_line(old, new)
}

/// The steps for `items` under `options`, and a warning for each duplicate line left out. `items` are
/// all the lines of all the files, in the order the files are read.
pub fn plan(items: &[Item], options: Options) -> (Vec<Step>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for item in items.iter().filter(|i| options.boot || !i.boot_only) {
        let at = *index.entry(item.path.as_str()).or_insert_with(|| {
            groups.push(Group {
                path: item.path.as_str(),
                items: Vec::new(),
                parent: None,
                children: Vec::new(),
            });
            groups.len() - 1
        });
        let group = &mut groups[at];
        if !group.items.iter().all(|old| compatible(old, item)) {
            warnings.push(format!(
                "{}: duplicate line for path \"{}\", ignoring",
                item.origin, item.path
            ));
        } else if group.items.iter().any(|old| same_line(old, item)) {
            // Said again: nothing to do twice.
        } else {
            group.items.push(item);
        }
    }
    for group in &mut groups {
        // What makes the path, then `Z`, then `z`; lines of one kind keep their order.
        group.items.sort_by_key(|i| match i.kind {
            Kind::ModeAll => 1,
            Kind::Mode => 2,
            _ => 0,
        });
    }
    for g in 0..groups.len() {
        let mut path = groups[g].path;
        while let Some(cut) = path.rfind('/') {
            path = &path[..cut];
            let parent = if path.is_empty() { "/" } else { path };
            if let Some(&p) = index.get(parent) {
                groups[g].parent = Some(p);
                groups[p].children.push(g);
                break;
            }
            if path.is_empty() {
                break;
            }
        }
    }
    let mut steps = Vec::new();
    // Everything is removed before anything is created, and a path's children go before it.
    if options.remove {
        let mut done = vec![false; groups.len()];
        for g in 0..groups.len() {
            remove_group(&groups, g, &mut done, &mut steps);
        }
    }
    if options.create {
        let mut done = vec![false; groups.len()];
        for g in 0..groups.len() {
            create_group(&groups, g, &mut done, &mut steps);
        }
    }
    (steps, warnings)
}

/// Lines for one path that say the same, whatever file and line they came from.
fn same_line(a: &Item, b: &Item) -> bool {
    (a.kind, a.force, a.mode, &a.argument) == (b.kind, b.force, b.mode, &b.argument)
}

fn remove_group(groups: &[Group], g: usize, done: &mut [bool], steps: &mut Vec<Step>) {
    if std::mem::replace(&mut done[g], true) {
        return;
    }
    for &child in &groups[g].children {
        remove_group(groups, child, done, steps);
    }
    for item in &groups[g].items {
        if item.kind.removes() {
            steps.push(Step::Remove((*item).clone()));
        }
    }
}

fn create_group(groups: &[Group], g: usize, done: &mut [bool], steps: &mut Vec<Step>) {
    if std::mem::replace(&mut done[g], true) {
        return;
    }
    if let Some(parent) = groups[g].parent {
        create_group(groups, parent, done, steps);
    }
    for item in &groups[g].items {
        if item.kind.creates() {
            steps.push(Step::Create((*item).clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(line: &str) -> Result<Item, String> {
        let (mut items, warnings) = parse(line, "t.conf");
        match items.pop() {
            Some(item) => Ok(item),
            None => Err(warnings.concat()),
        }
    }

    #[test]
    fn a_line_has_its_columns() {
        let i = one("d! /var/lib/x 0750 root root 1d").unwrap();
        assert_eq!(
            (i.kind, i.boot_only, i.force, i.quiet),
            (Kind::Dir, true, false, false)
        );
        assert_eq!(
            (i.path.as_str(), i.mode, i.argument),
            ("/var/lib/x", Some(0o750), None)
        );
        assert_eq!(i.origin, "t.conf:1");
        let i = one("f+- /v/f - - - - one\\ntwo three").unwrap();
        assert_eq!(
            (i.kind, i.force, i.quiet, i.mode),
            (Kind::File, true, true, None)
        );
        assert_eq!(i.argument.as_deref(), Some("one\ntwo three"));
        // F is f+, the quotes of the mode are taken off and those of the argument are not (systemd
        // writes them), and missing columns are `-`.
        let i = one("F /v/F \"0600\" - - - 'a b'").unwrap();
        assert_eq!((i.kind, i.force, i.mode), (Kind::File, true, Some(0o600)));
        assert_eq!(i.argument.as_deref(), Some("'a b'"));
        assert_eq!(
            one("f /v/F - - - - \"a b\" c").unwrap().argument.as_deref(),
            Some("\"a b\" c")
        );
        let i = one("r /v/x").unwrap();
        assert_eq!((i.kind, i.mode, i.argument), (Kind::Remove, None, None));
        assert_eq!(one("d \"/v/quo ted\" 0755").unwrap().path, "/v/quo ted");
        assert_eq!(one("d /v/x%%y").unwrap().path, "/v/x%y");
        // Paths are simplified, as systemd does, so the same path is the same path.
        for p in ["/v/x/", "//v//x", "/v/./x", "/v/x/.", "/v/x//./"] {
            assert_eq!(one(&format!("d {p}")).unwrap().path, "/v/x", "{p}");
        }
        assert_eq!(one("d /").unwrap().path, "/");
        assert_eq!(one("d /v/../x").unwrap().path, "/v/../x");
        assert_eq!(
            one("L /v/l - - - - /t").unwrap().argument.as_deref(),
            Some("/t")
        );
    }

    #[test]
    fn what_cant_be_read_is_skipped_with_a_warning() {
        for (line, why) in [
            ("x /v/x", "type 'x' is not supported"),
            ("d= /v/x", "modifier '=' is not supported"),
            ("d", "no path"),
            ("d v/x", "path 'v/x' is not absolute"),
            ("d /v/*", "path '/v/*' is a glob, which is not supported"),
            ("d /v/%t", "specifier in '/v/%t' is not supported"),
            ("d /v/x b", "invalid mode 'b'"),
            ("d /v/x 0999", "invalid mode '0999'"),
            ("d /v/x 17777", "invalid mode '17777'"),
            ("d /v/x +755", "invalid mode '+755'"),
            ("d /v/x -755", "invalid mode '-755'"),
            ("d /v/x 0x1ed", "invalid mode '0x1ed'"),
            ("f /v/x - - - - %t", "specifier in '%t' is not supported"),
            (
                "L /v/x - - - - /run/%t/y",
                "specifier in '/run/%t/y' is not supported",
            ),
            (
                "f /v/x - - - - 100%",
                "specifier in '100%' is not supported",
            ),
            ("d \"/v/x", "an unterminated quote"),
            ("f /v/x - - - - a\\qb", "unknown escape '\\q'"),
            ("f /v/x - - - - a\\", "a trailing backslash"),
        ] {
            let err = one(line).unwrap_err();
            assert!(err.ends_with(why), "{line}: {err}");
            assert!(err.starts_with("t.conf:1: "), "{line}: {err}");
        }
        let (items, warnings) = parse("# c\n\n; c\nx /a\nd /b\n", "t");
        assert_eq!(
            (items.len(), warnings),
            (1, vec!["t:4: type 'x' is not supported".into()])
        );
    }

    fn items(text: &str) -> Vec<Item> {
        let (items, warnings) = parse(text, "t");
        assert_eq!(warnings, Vec::<String>::new());
        items
    }

    fn steps(text: &str, create: bool, remove: bool, boot: bool) -> (Vec<String>, Vec<String>) {
        let (steps, warnings) = plan(
            &items(text),
            Options {
                create,
                remove,
                boot,
            },
        );
        let steps = steps
            .iter()
            .map(|s| match s {
                Step::Create(i) => format!("create {}", i.path),
                Step::Remove(i) => format!("remove {}", i.path),
            })
            .collect();
        (steps, warnings)
    }

    #[test]
    fn create_and_remove_pick_their_types() {
        let conf = "d /a\nD /b\nf /c\nL /d\nr /e\nR /f\nz /g\nZ /h";
        let (s, _) = steps(conf, true, false, false);
        assert_eq!(
            s,
            [
                "create /a",
                "create /b",
                "create /c",
                "create /d",
                "create /g",
                "create /h"
            ]
        );
        let (s, _) = steps(conf, false, true, false);
        assert_eq!(s, ["remove /b", "remove /e", "remove /f"]);
        assert_eq!(steps(conf, false, false, false).0, Vec::<String>::new());
        // Everything is removed before anything is created, whatever the order of the lines, and a
        // path is made after the path above it that has a line, as systemd does.
        let (s, _) = steps("f /b/file\nD /b\nd /a", true, true, false);
        assert_eq!(s, ["remove /b", "create /b", "create /b/file", "create /a"]);
        let (s, _) = steps("d /a\nf /b/file\nD /b\nR /a/x\nr /a/x/y", true, true, false);
        assert_eq!(
            s,
            [
                "remove /a/x/y",
                "remove /a/x",
                "remove /b",
                "create /a",
                "create /b",
                "create /b/file"
            ]
        );
    }

    #[test]
    fn boot_lines_need_boot() {
        let conf = "d! /a\nd /b\nr! /c";
        assert_eq!(steps(conf, true, true, false).0, ["create /b"]);
        assert_eq!(
            steps(conf, true, true, true).0,
            ["remove /c", "create /a", "create /b"]
        );
        // A boot-only line isn't a duplicate when it isn't read.
        let (s, w) = steps("d! /a 0700\nd /a 0755", true, false, false);
        assert_eq!((s, w), (vec!["create /a".to_string()], vec![]));
    }

    #[test]
    fn the_first_line_for_a_path_wins() {
        let (s, w) = steps("d /a 0750\nf /a\nL+ /a\nd /b", true, false, false);
        assert_eq!(s, ["create /a", "create /b"]);
        assert_eq!(
            w,
            [
                "t:2: duplicate line for path \"/a\", ignoring",
                "t:3: duplicate line for path \"/a\", ignoring"
            ]
        );
        let (steps, _) = plan(
            &items("d /a 0750\nd /a 0700"),
            Options {
                create: true,
                ..Default::default()
            },
        );
        assert!(matches!(&steps[..], [Step::Create(i)] if i.mode == Some(0o750)));
    }

    #[test]
    fn mode_lines_all_apply_after_what_makes_the_path() {
        // systemd sorts the lines of one path: what makes it, then `Z`, then `z`, each in file order.
        let (steps, w) = plan(
            &items("z /a 0640\nd /a 0755\nZ /a 0500\nz /a 0644"),
            Options {
                create: true,
                ..Default::default()
            },
        );
        assert!(w.is_empty());
        let got: Vec<(Kind, Option<u32>)> = steps
            .iter()
            .map(|s| match s {
                Step::Create(i) => (i.kind, i.mode),
                Step::Remove(_) => unreachable!(),
            })
            .collect();
        assert_eq!(
            got,
            [
                (Kind::Dir, Some(0o755)),
                (Kind::ModeAll, Some(0o500)),
                (Kind::Mode, Some(0o640)),
                (Kind::Mode, Some(0o644)),
            ]
        );
    }

    #[test]
    fn paths_are_merged_after_simplifying_and_processed_in_the_order_of_their_lines() {
        // `/v/x/` is `/v/x`: the second line is a conflict, the first one wins.
        let (s, w) = steps(
            "d /v/x/ 0700\nd /v/x 0755\nd //v/./x 0711",
            true,
            false,
            false,
        );
        assert_eq!(s, ["create /v/x"]);
        assert_eq!(
            w,
            [
                "t:2: duplicate line for path \"/v/x\", ignoring",
                "t:3: duplicate line for path \"/v/x\", ignoring"
            ]
        );
        // Not sorted, by bytes or by component: the first line of a path first, a parent before
        // its child.
        let (s, w) = steps("d /z\nd /a-b\nd /a/b\nd /a", true, false, false);
        assert!(w.is_empty());
        assert_eq!(s, ["create /z", "create /a-b", "create /a", "create /a/b"]);
        // The line that is said again is not a conflict, and is done once.
        let (s, w) = steps("d /a 0700\nd /a 0700\nf /a\n", true, false, false);
        assert_eq!(s, ["create /a"]);
        assert_eq!(w, ["t:3: duplicate line for path \"/a\", ignoring"]);
        // The closest path above that has a line is the parent, not a farther one.
        let (s, _) = steps("d /a/b/c\nd /a\nd /a/b/c/d\nd /a/b", true, false, false);
        assert_eq!(
            s,
            [
                "create /a",
                "create /a/b",
                "create /a/b/c",
                "create /a/b/c/d"
            ]
        );
        // And the root is above everything.
        let (s, _) = steps("d /a/b\nz /", true, false, false);
        assert_eq!(s, ["create /", "create /a/b"]);
    }

    #[test]
    fn specifiers_are_expanded_in_the_path_and_the_argument_of_f_and_l() {
        let i = one("f /v/f - - - - 100%%").unwrap();
        assert_eq!(i.argument.as_deref(), Some("100%"));
        let i = one("L /v/l - - - - /a/%%/b").unwrap();
        assert_eq!(i.argument.as_deref(), Some("/a/%/b"));
        let i = one("F /v/%%f - - - - x%%y").unwrap();
        assert_eq!(
            (i.path.as_str(), i.argument.as_deref()),
            ("/v/%f", Some("x%y"))
        );
        // A line with one that is not understood is skipped with a warning, argument or path.
        assert!(one("L /v/l - - - - /run/%t/y").is_err());
        assert!(one("f /v/%t").is_err());
        // Other types have no argument that is used, and a `%` there is just text.
        assert!(one("d /v/x - - - - %t").is_ok());
    }
}
