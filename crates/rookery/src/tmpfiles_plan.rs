//! What `systemd-tmpfiles` would do with a `tmpfiles.d(5)` configuration: the lines read, the merge
//! rules, and the order and the selection of `--create`, `--remove` and `--boot`. Nothing here touches
//! the file system; [`crate::tmpfiles_apply`] carries the plan out.
//!
//! The merge rules were measured against systemd 262 (`tests/tmpfiles/*.fixture`, recorded from
//! `systemd-tmpfiles --root=`):
//!
//! - A line with `!` is read only with `--boot`, before anything else is decided.
//! - Of several lines for one path, the first (in file order, files by name) is used and the rest are
//!   ignored with a warning. `z` and `Z` lines are the exception: each one applies, in file order.
//! - Paths are processed in sorted order; for one path, its lines in file order. With both `--create`
//!   and `--remove`, an item removes before it creates, so `D /dir` followed by `f /dir/file` leaves
//!   the file.
//! - A line that can't be read is skipped with a warning and the rest carries on.
//!
//! Only `d D f F L r R z Z` (with `+`, `!` and `-`) are understood; any other line is skipped with a
//! warning, and so is a glob, a specifier other than `%%`, or a mode other than octal. User, group and
//! age columns are ignored: the one user of the guest owns everything, as in
//! [`crate::tmpfiles::without_ownership`].

use std::collections::BTreeSet;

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
    item.path = specifiers(&path)?;
    if !item.path.starts_with('/') {
        return Err(format!("path '{}' is not absolute", item.path));
    }
    if let Some(m) = field(2) {
        let m = unquote(m)?;
        item.mode = Some(
            u32::from_str_radix(&m, 8)
                .ok()
                .filter(|m| *m <= 0o7777)
                .ok_or_else(|| format!("invalid mode '{m}'"))?,
        );
    }
    // The argument is the rest of the line, after the age.
    if let Some(end) = spans.get(5).map(|r| r.end) {
        let rest = line[end..].trim();
        if !rest.is_empty() && rest != "-" {
            item.argument = Some(unquote(rest)?);
        }
    }
    Ok(item)
}

/// `%%` is the only specifier understood.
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
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            _ => out.push(c),
        }
    }
    if quote.is_some() {
        return Err("an unterminated quote".into());
    }
    Ok(out)
}

/// The steps for `items` under `options`, and a warning for each duplicate line left out. `items` are
/// all the lines of all the files, in the order the files are read.
pub fn plan(items: &[Item], options: Options) -> (Vec<Step>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut seen = BTreeSet::new();
    let mut kept: Vec<&Item> = Vec::new();
    for item in items.iter().filter(|i| options.boot || !i.boot_only) {
        if !item.kind.adjusts() && !seen.insert(item.path.as_str()) {
            warnings.push(format!(
                "{}: duplicate line for path \"{}\", ignoring",
                item.origin, item.path
            ));
        } else {
            kept.push(item);
        }
    }
    // Stable, so one path keeps its lines in file order.
    kept.sort_by(|a, b| a.path.cmp(&b.path));
    let mut steps = Vec::new();
    for item in kept {
        if options.remove && item.kind.removes() {
            steps.push(Step::Remove(item.clone()));
        }
        if options.create && item.kind.creates() {
            steps.push(Step::Create(item.clone()));
        }
    }
    (steps, warnings)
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
        // F is f+, the argument keeps its quotes' content, and missing columns are `-`.
        let i = one("F /v/F \"0600\" - - - 'a b'").unwrap();
        assert_eq!((i.kind, i.force, i.mode), (Kind::File, true, Some(0o600)));
        assert_eq!(i.argument.as_deref(), Some("a b"));
        let i = one("r /v/x").unwrap();
        assert_eq!((i.kind, i.mode, i.argument), (Kind::Remove, None, None));
        assert_eq!(one("d \"/v/quo ted\" 0755").unwrap().path, "/v/quo ted");
        assert_eq!(one("d /v/x%%y").unwrap().path, "/v/x%y");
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
        // An item removes before it creates, and paths go in order.
        let (s, _) = steps("f /b/file\nD /b\nd /a", true, true, false);
        assert_eq!(s, ["create /a", "remove /b", "create /b", "create /b/file"]);
    }

    #[test]
    fn boot_lines_need_boot() {
        let conf = "d! /a\nd /b\nr! /c";
        assert_eq!(steps(conf, true, true, false).0, ["create /b"]);
        assert_eq!(
            steps(conf, true, true, true).0,
            ["create /a", "create /b", "remove /c"]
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
    fn mode_lines_all_apply_in_file_order() {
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
                (Kind::Mode, Some(0o640)),
                (Kind::Dir, Some(0o755)),
                (Kind::ModeAll, Some(0o500)),
                (Kind::Mode, Some(0o644)),
            ]
        );
    }
}
