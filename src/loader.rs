//! Finding and reading a unit, as `systemd.unit(5)` describes:
//!
//! - The **fragment** is the first file named after the unit on the search path. An instance with no
//!   file of its own uses its template's (`foo@bar.service` falls back to `foo@.service`).
//! - A fragment that is a symlink to `/dev/null`, or an empty file, **masks** the unit.
//! - A symlink whose target is in a directory on the search path, under another name of the same type,
//!   is an **alias**: the unit is loaded under the target's name, found on the search path as usual
//!   (the target file itself need not exist), and the link's name is one of its names. A symlink that
//!   leads out of the search path is a **linked unit file**: it is followed for the contents, and the
//!   unit keeps the link's name.
//! - A unit knows **every alias** on the search path, whichever name it was asked for:
//!   `gdm.service` loaded as itself still has `display-manager.service` among its names, and a
//!   template's aliases (`foo@.service` linked to `bar@.service`) are aliases of each instance.
//! - **Drop-ins** are `*.conf` files in `<name>.d/` directories, for every name of the unit, its
//!   template, its dash prefixes (`foo-.service.d/` applies to `foo-bar.service`) and its type
//!   (`service.d/`). They apply in file-name order whichever directory they are in. Of two with the
//!   same file name, the one in the higher-priority directory wins (and, in the same directory, the
//!   one for the more specific name). A drop-in linked to `/dev/null` masks lower ones of that name.
//! - `<name>.wants/`, `.requires/` and `.upholds/` directories add dependencies, for every name.
//!
//! A [`Loader`] reads the alias links once, on its first load, as systemd does at `daemon-reload`;
//! make a new one after the unit files change. Not done here: `[Install] Alias=`, which only matters
//! for enabling.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use crate::name::{NameError, UnitName};
use crate::paths::SearchPath;
use crate::syntax::{self, SyntaxWarning};

/// The load state `systemctl status` shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadState {
    Loaded,
    NotFound,
    Masked,
    /// The fragment exists but couldn't be read.
    Error(String),
}

impl LoadState {
    /// The string systemd uses for `LoadState`.
    pub fn as_str(&self) -> &'static str {
        match self {
            LoadState::Loaded => "loaded",
            LoadState::NotFound => "not-found",
            LoadState::Masked => "masked",
            LoadState::Error(_) => "error",
        }
    }
}

/// One `Key=Value` from the fragment or a drop-in, with where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub section: String,
    pub key: String,
    pub value: String,
    pub file: PathBuf,
    pub line: usize,
}

/// Something wrong in a file the unit was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWarning {
    pub file: PathBuf,
    pub message: String,
}

impl FileWarning {
    fn syntax(file: &Path, w: &SyntaxWarning) -> FileWarning {
        FileWarning {
            file: file.to_path_buf(),
            message: w.to_string(),
        }
    }
}

/// A unit as read from disk, before anything is run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedUnit {
    /// The name the unit is known by: the alias target if the requested name was an alias.
    pub id: UnitName,
    /// Every name of the unit, `id` first.
    pub names: Vec<UnitName>,
    pub state: LoadState,
    /// The file the unit was read from, with symlinks resolved.
    pub fragment: Option<PathBuf>,
    pub dropins: Vec<PathBuf>,
    /// Fragment first, then each drop-in, each in file order.
    pub assignments: Vec<Assignment>,
    /// Section headers seen, in order, without repeats.
    pub sections: Vec<String>,
    /// From `.wants/` directories (not from `Wants=`, which is in `assignments`).
    pub wants_dir: Vec<UnitName>,
    pub requires_dir: Vec<UnitName>,
    pub upholds_dir: Vec<UnitName>,
    pub warnings: Vec<FileWarning>,
}

impl LoadedUnit {
    fn empty(name: &UnitName, state: LoadState) -> LoadedUnit {
        LoadedUnit {
            id: name.clone(),
            names: vec![name.clone()],
            state,
            fragment: None,
            dropins: Vec::new(),
            assignments: Vec::new(),
            sections: Vec::new(),
            wants_dir: Vec::new(),
            requires_dir: Vec::new(),
            upholds_dir: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// The assignments to `section`/`key` that still count: for list settings, an empty assignment
    /// clears everything before it (`systemd.unit(5)`), so only what follows the last empty one is kept.
    pub fn list(&self, section: &str, key: &str) -> Vec<&Assignment> {
        let all: Vec<&Assignment> = self
            .assignments
            .iter()
            .filter(|a| a.section == section && a.key == key)
            .collect();
        match all.iter().rposition(|a| a.value.is_empty()) {
            Some(i) => all[i + 1..].to_vec(),
            None => all,
        }
    }

    /// The words of a list setting, after resets: `Wants=a b` and `Wants=c` give `[a, b, c]`.
    /// Assignments with an unterminated quote are skipped (systemd rejects them).
    pub fn words(&self, section: &str, key: &str) -> Vec<String> {
        self.list(section, key)
            .into_iter()
            .filter_map(|a| syntax::split_words(&a.value))
            .flatten()
            .collect()
    }

    /// The value of a single-valued setting: the last assignment wins, and an empty one means the
    /// default (`None`).
    pub fn value(&self, section: &str, key: &str) -> Option<&str> {
        self.assignments
            .iter()
            .rev()
            .find(|a| a.section == section && a.key == key)
            .map(|a| a.value.as_str())
            .filter(|v| !v.is_empty())
    }

    /// A boolean setting; `None` if unset or not a boolean.
    pub fn bool(&self, section: &str, key: &str) -> Option<bool> {
        self.value(section, key).and_then(syntax::parse_bool)
    }
}

/// Reads units from a [`SearchPath`].
#[derive(Clone, Debug)]
pub struct Loader {
    path: SearchPath,
    /// Unit name to the names linked to it as aliases, read on first use.
    aliases: OnceLock<BTreeMap<UnitName, BTreeSet<UnitName>>>,
}

/// How deep a chain of alias links may go before the unit is reported as unreadable.
const MAX_ALIAS_DEPTH: usize = 16;

impl Loader {
    pub fn new(path: SearchPath) -> Loader {
        Loader {
            path,
            aliases: OnceLock::new(),
        }
    }

    pub fn search_path(&self) -> &SearchPath {
        &self.path
    }

    /// Loads a unit by name; a bad name is the only error.
    pub fn load_str(&self, name: &str) -> Result<LoadedUnit, NameError> {
        Ok(self.load(&UnitName::parse(name)?))
    }

    pub fn load(&self, name: &UnitName) -> LoadedUnit {
        let found = match self.find_fragment(name, 0) {
            Found::Fragment { id, file } => (id, file),
            Found::Masked => return self.finish(self.empty(name, LoadState::Masked), name),
            Found::Nothing => return self.finish(self.empty(name, LoadState::NotFound), name),
            Found::Unreadable(e) => {
                return self.finish(self.empty(name, LoadState::Error(e)), name)
            }
        };
        let (id, file) = found;
        let mut unit = self.empty(&id, LoadState::Loaded);
        if !unit.names.contains(name) {
            unit.names.insert(1, name.clone());
        }
        match fs::read_to_string(&file) {
            Ok(text) => add_file(&mut unit, &file, &text),
            Err(e) => unit.state = LoadState::Error(format!("{}: {e}", file.display())),
        }
        unit.fragment = Some(file);
        self.finish(unit, name)
    }

    /// An empty unit named `id`, with every alias the search path links to it.
    fn empty(&self, id: &UnitName, state: LoadState) -> LoadedUnit {
        let mut unit = LoadedUnit::empty(id, state);
        for alias in self.aliases_of(id) {
            if !unit.names.contains(&alias) {
                unit.names.push(alias);
            }
        }
        unit
    }

    /// The names linked to `id` as aliases, directly or through other aliases, sorted. An instance
    /// also gets its template's aliases, instantiated (`systemd.unit(5)`: a template alias "applies
    /// to all instances of the template").
    pub fn aliases_of(&self, id: &UnitName) -> Vec<UnitName> {
        let index = self.aliases.get_or_init(|| self.read_aliases());
        let mut out: BTreeSet<UnitName> = BTreeSet::new();
        let mut todo = vec![id.clone()];
        while let Some(name) = todo.pop() {
            let mut direct: Vec<UnitName> =
                index.get(&name).into_iter().flatten().cloned().collect();
            if let Some(template) = name.template() {
                direct.extend(
                    index
                        .get(&template)
                        .into_iter()
                        .flatten()
                        .filter_map(|t| t.instantiate(name.instance())),
                );
            }
            for alias in direct {
                if &alias != id && out.insert(alias.clone()) {
                    todo.push(alias);
                }
            }
        }
        out.into_iter().collect()
    }

    /// Every alias link on the search path, as target name to link names. Only the link that loading
    /// its name would find counts: a file of the same name in a higher-priority directory hides it.
    fn read_aliases(&self) -> BTreeMap<UnitName, BTreeSet<UnitName>> {
        let mut index: BTreeMap<UnitName, BTreeSet<UnitName>> = BTreeMap::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for dir in self.path.dirs() {
            let Ok(rd) = fs::read_dir(dir) else { continue };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(fs::DirEntry::file_name);
            for entry in entries {
                let file_name = entry.file_name().to_string_lossy().into_owned();
                let Ok(name) = UnitName::parse(&file_name) else {
                    continue;
                };
                if seen.contains(&file_name) {
                    continue;
                }
                let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
                if !is_link {
                    if entry.file_type().is_ok_and(|t| t.is_file()) {
                        seen.insert(file_name);
                    }
                    continue;
                }
                match self.link_kind(dir, &entry.path()) {
                    Link::Alias(target) => {
                        seen.insert(file_name);
                        if let Some(target) = alias_target(&target, &name, &name) {
                            index.entry(target).or_default().insert(name);
                        }
                    }
                    Link::Mask => {
                        seen.insert(file_name);
                    }
                    // A dangling linked file is skipped when loading, so it hides nothing.
                    Link::Linked => {
                        if fs::metadata(entry.path()).is_ok() {
                            seen.insert(file_name);
                        }
                    }
                }
            }
        }
        index
    }

    /// What the top-level symlink `link` in `dir` means (`systemd.unit(5)`, "linked unit files"
    /// versus "unit file aliases").
    fn link_kind(&self, dir: &Path, link: &Path) -> Link {
        let Ok(target) = fs::read_link(link) else {
            return Link::Linked;
        };
        let absolute = normalize(&dir.join(&target));
        // A link that only reaches /dev/null through other links is followed as a linked file, and
        // masks when loading resolves it.
        if absolute == Path::new("/dev/null") {
            return Link::Mask;
        }
        let in_path = absolute
            .parent()
            .is_some_and(|p| self.path.rank(p).is_some());
        let target_name = absolute
            .file_name()
            .and_then(|n| UnitName::parse(&n.to_string_lossy()).ok());
        match target_name {
            Some(t) if in_path && link.file_name() != absolute.file_name() => Link::Alias(t),
            _ => Link::Linked,
        }
    }

    /// Adds drop-ins and dependency directories. Done for masked and missing units too: systemd still
    /// reports their drop-ins, and `.wants/` of a missing unit is harmless.
    fn finish(&self, mut unit: LoadedUnit, requested: &UnitName) -> LoadedUnit {
        let names = unit.names.clone();
        if unit.state == LoadState::Loaded {
            for file in self.dropins(&names) {
                match fs::read_to_string(&file) {
                    Ok(text) => add_file(&mut unit, &file, &text),
                    Err(e) => unit.warnings.push(FileWarning {
                        file: file.clone(),
                        message: e.to_string(),
                    }),
                }
                unit.dropins.push(file);
            }
        }
        let mut all_names = names.clone();
        for t in names
            .iter()
            .chain([requested])
            .filter_map(UnitName::template)
        {
            if !all_names.contains(&t) {
                all_names.push(t);
            }
        }
        let instance = requested
            .is_instance()
            .then(|| requested.instance().to_string());
        unit.wants_dir = self.dep_dir(&all_names, "wants", instance.as_deref(), &mut unit.warnings);
        unit.requires_dir = self.dep_dir(
            &all_names,
            "requires",
            instance.as_deref(),
            &mut unit.warnings,
        );
        unit.upholds_dir = self.dep_dir(
            &all_names,
            "upholds",
            instance.as_deref(),
            &mut unit.warnings,
        );
        unit
    }

    fn find_fragment(&self, name: &UnitName, depth: usize) -> Found {
        if depth > MAX_ALIAS_DEPTH {
            return Found::Unreadable(format!("{name}: too many levels of aliases"));
        }
        let mut candidates = vec![name.clone()];
        candidates.extend(name.template());
        for candidate in &candidates {
            for dir in self.path.dirs() {
                let path = dir.join(candidate.to_string());
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    match self.link_kind(dir, &path) {
                        Link::Mask => return Found::Masked,
                        Link::Alias(target) => {
                            if let Some(id) = alias_target(&target, name, candidate) {
                                return self.find_fragment(&id, depth + 1);
                            }
                        }
                        Link::Linked => {}
                    }
                }
                let resolved = match fs::canonicalize(&path) {
                    Ok(r) => r,
                    // A dangling link names nothing; keep looking, as for a missing file.
                    Err(_) => continue,
                };
                if resolved == Path::new("/dev/null") {
                    return Found::Masked;
                }
                let target_meta = match fs::metadata(&resolved) {
                    Ok(m) => m,
                    Err(e) => return Found::Unreadable(format!("{}: {e}", path.display())),
                };
                if !target_meta.is_file() {
                    continue;
                }
                if target_meta.len() == 0 {
                    return Found::Masked;
                }
                return Found::Fragment {
                    id: name.clone(),
                    file: resolved,
                };
            }
        }
        Found::Nothing
    }

    /// Drop-in files for `names`, in the order they apply.
    pub fn dropins(&self, names: &[UnitName]) -> Vec<PathBuf> {
        // Drop-in directory names, most specific first.
        let mut dir_names: Vec<String> = Vec::new();
        let mut add = |s: String| {
            if !dir_names.contains(&s) {
                dir_names.push(s);
            }
        };
        for n in names {
            add(format!("{n}.d"));
        }
        for n in names {
            if let Some(t) = n.template() {
                add(format!("{t}.d"));
            }
        }
        for n in names {
            for p in n.dash_prefixes() {
                add(format!("{p}.d"));
            }
        }
        if let Some(n) = names.first() {
            add(format!("{}.d", n.ty().suffix()));
        }

        // File name -> path. Directories are visited by priority, then by specificity, so the first
        // file found under a name is the one that applies.
        let mut best: BTreeMap<String, PathBuf> = BTreeMap::new();
        for dir in self.path.dirs() {
            for dn in &dir_names {
                let Ok(rd) = fs::read_dir(dir.join(dn)) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let file_name = entry.file_name().to_string_lossy().into_owned();
                    if !file_name.ends_with(".conf") {
                        continue;
                    }
                    best.entry(file_name).or_insert_with(|| entry.path());
                }
            }
        }
        best.into_values().filter(|p| !is_masked_file(p)).collect()
    }

    fn dep_dir(
        &self,
        names: &[UnitName],
        kind: &str,
        instance: Option<&str>,
        warnings: &mut Vec<FileWarning>,
    ) -> Vec<UnitName> {
        let mut out: Vec<UnitName> = Vec::new();
        for dir in self.path.dirs() {
            for n in names {
                let d = dir.join(format!("{n}.{kind}"));
                let Ok(rd) = fs::read_dir(&d) else { continue };
                let mut entries: Vec<String> = rd
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                entries.sort();
                for e in entries {
                    let dep = match UnitName::parse(&e) {
                        Ok(dep) => dep,
                        Err(err) => {
                            warnings.push(FileWarning {
                                file: d.join(&e),
                                message: err.to_string(),
                            });
                            continue;
                        }
                    };
                    let dep = if dep.is_template() {
                        match instance.and_then(|i| dep.instantiate(i)) {
                            Some(d) => d,
                            None => {
                                warnings.push(FileWarning {
                                    file: d.join(&e),
                                    message: "template with no instance to fill it, ignoring"
                                        .into(),
                                });
                                continue;
                            }
                        }
                    } else {
                        dep
                    };
                    if !out.contains(&dep) {
                        out.push(dep);
                    }
                }
            }
        }
        out
    }

    /// Every unit file name on the search path, masked ones included. For `ListUnitFiles`.
    pub fn unit_file_names(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for dir in self.path.dirs() {
            let Ok(rd) = fs::read_dir(dir) else { continue };
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let is_file_or_link = e
                    .file_type()
                    .map(|t| t.is_file() || t.is_symlink())
                    .unwrap_or(false);
                if is_file_or_link && UnitName::parse(&n).is_ok() {
                    out.insert(n);
                }
            }
        }
        out
    }
}

enum Found {
    Fragment { id: UnitName, file: PathBuf },
    Masked,
    Nothing,
    Unreadable(String),
}

/// What a top-level symlink on the search path is.
enum Link {
    /// To `/dev/null`.
    Mask,
    /// To a unit name in a directory on the search path.
    Alias(UnitName),
    /// Out of the search path, or to a file of the same name: followed for the contents only.
    Linked,
}

/// The unit `candidate` (found as a link to `target` while loading `requested`) is an alias of, if
/// the link is a valid alias: same type, and a template only for a template or an instance. An
/// instance that resolved through its template's link to another template keeps its instance.
fn alias_target(target: &UnitName, requested: &UnitName, candidate: &UnitName) -> Option<UnitName> {
    if target.ty() != requested.ty() || target == candidate {
        return None;
    }
    if target.is_template() {
        if requested.is_instance() {
            return target.instantiate(requested.instance());
        }
        // A template may be aliased by another template; a plain name has no instance to fill one.
        return requested.is_template().then(|| target.clone());
    }
    Some(target.clone())
}

/// `path` with `.` and `..` resolved without touching the file system, as a symlink's target is read
/// relative to its directory.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// A link to `/dev/null` or an empty file. `/dev/null` reports a length of zero too.
fn is_masked_file(p: &Path) -> bool {
    match fs::canonicalize(p) {
        Ok(r) => fs::metadata(r).map(|m| m.len() == 0).unwrap_or(false),
        Err(_) => true,
    }
}

fn add_file(unit: &mut LoadedUnit, file: &Path, text: &str) {
    let parsed = syntax::parse(text);
    for w in &parsed.warnings {
        unit.warnings.push(FileWarning::syntax(file, w));
    }
    for s in parsed.sections {
        if !unit.sections.contains(&s) {
            unit.sections.push(s);
        }
    }
    unit.assignments
        .extend(parsed.entries.into_iter().map(|e| Assignment {
            section: e.section,
            key: e.key,
            value: e.value,
            file: file.to_path_buf(),
            line: e.line,
        }));
}

#[cfg(test)]
pub(crate) mod testdir {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A directory under the system temp dir, removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> TempDir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "rookery-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn write(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }

        pub fn link(&self, rel: &str, target: impl AsRef<Path>) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &p).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testdir::TempDir;
    use super::*;

    /// `etc` above `run` above `usr`, like the real path.
    fn setup() -> (TempDir, Loader) {
        let t = TempDir::new();
        for d in ["etc", "run", "usr"] {
            fs::create_dir_all(t.path().join(d)).unwrap();
        }
        let loader = Loader::new(SearchPath::from_dirs(
            ["etc", "run", "usr"].map(|d| t.path().join(d)),
        ));
        (t, loader)
    }

    fn values(u: &LoadedUnit, s: &str, k: &str) -> Vec<String> {
        u.list(s, k).into_iter().map(|a| a.value.clone()).collect()
    }

    #[test]
    fn first_fragment_wins() {
        let (t, l) = setup();
        t.write("usr/a.service", "[Unit]\nDescription=vendor\n");
        t.write("etc/a.service", "[Unit]\nDescription=admin\n");
        let u = l.load_str("a.service").unwrap();
        assert_eq!(u.state, LoadState::Loaded);
        assert_eq!(u.value("Unit", "Description"), Some("admin"));
        assert_eq!(
            u.fragment.as_deref(),
            Some(
                fs::canonicalize(t.path().join("etc/a.service"))
                    .unwrap()
                    .as_path()
            )
        );
        assert_eq!(u.state.as_str(), "loaded");
    }

    #[test]
    fn not_found_and_bad_name() {
        let (_t, l) = setup();
        let u = l.load_str("nope.service").unwrap();
        assert_eq!(u.state, LoadState::NotFound);
        assert_eq!(u.state.as_str(), "not-found");
        assert!(l.load_str("nope").is_err());
    }

    #[test]
    fn masks() {
        let (t, l) = setup();
        t.write("usr/a.service", "[Unit]\nDescription=x\n");
        t.link("etc/a.service", "/dev/null");
        assert_eq!(l.load_str("a.service").unwrap().state, LoadState::Masked);
        t.write("usr/b.service", "");
        assert_eq!(l.load_str("b.service").unwrap().state, LoadState::Masked);
        assert_eq!(LoadState::Masked.as_str(), "masked");
    }

    #[test]
    fn dangling_link_is_skipped() {
        let (t, l) = setup();
        t.link("etc/a.service", t.path().join("missing/a.service"));
        t.write("usr/a.service", "[Unit]\nDescription=vendor\n");
        assert_eq!(
            l.load_str("a.service")
                .unwrap()
                .value("Unit", "Description"),
            Some("vendor")
        );
    }

    #[test]
    fn templates_and_instances() {
        let (t, l) = setup();
        t.write(
            "usr/getty@.service",
            "[Service]\nExecStart=/sbin/agetty %I\n",
        );
        let u = l.load_str("getty@tty1.service").unwrap();
        assert_eq!(u.state, LoadState::Loaded);
        assert_eq!(u.id.to_string(), "getty@tty1.service");
        assert_eq!(u.value("Service", "ExecStart"), Some("/sbin/agetty %I"));

        // An instance's own file beats the template's.
        t.write("usr/getty@tty2.service", "[Service]\nExecStart=/special\n");
        assert_eq!(
            l.load_str("getty@tty2.service")
                .unwrap()
                .value("Service", "ExecStart"),
            Some("/special")
        );

        // A masked template masks its instances.
        t.link("etc/getty@.service", "/dev/null");
        assert_eq!(
            l.load_str("getty@tty1.service").unwrap().state,
            LoadState::Masked
        );
    }

    #[test]
    fn aliases() {
        let (t, l) = setup();
        let gdm = t.write("usr/gdm.service", "[Unit]\nDescription=GDM\n");
        t.link("etc/display-manager.service", &gdm);
        let u = l.load_str("display-manager.service").unwrap();
        assert_eq!(u.id.to_string(), "gdm.service");
        let names: Vec<String> = u.names.iter().map(|n| n.to_string()).collect();
        assert_eq!(names, vec!["gdm.service", "display-manager.service"]);

        // Drop-ins for either name apply.
        t.write(
            "etc/display-manager.service.d/a.conf",
            "[Unit]\nDescription=by alias\n",
        );
        t.write("run/gdm.service.d/b.conf", "[Unit]\nAfter=x.target\n");
        let u = l.load_str("display-manager.service").unwrap();
        assert_eq!(u.dropins.len(), 2);
        assert_eq!(u.value("Unit", "Description"), Some("by alias"));

        // A link to a template, through an instance: the instance carries over.
        let tmpl = t.write("usr/real@.service", "[Unit]\nDescription=real %i\n");
        t.link("usr/other@.service", &tmpl);
        assert_eq!(
            l.load_str("other@x.service").unwrap().id.to_string(),
            "real@x.service"
        );

        // An instance linked to a plain name is that name.
        t.link("usr/inst@y.service", &gdm);
        assert_eq!(
            l.load_str("inst@y.service").unwrap().id.to_string(),
            "gdm.service"
        );

        // A link to another type isn't an alias.
        let sock = t.write("usr/s.socket", "[Socket]\nListenStream=/x\n");
        t.link("usr/s2.service", &sock);
        assert_eq!(
            l.load_str("s2.service").unwrap().id.to_string(),
            "s2.service"
        );
    }

    #[test]
    fn dropin_order_and_override() {
        let (t, l) = setup();
        t.write("usr/a-b-c.service", "[Unit]\nAfter=one.target\n");
        t.write(
            "usr/a-b-c.service.d/20-vendor.conf",
            "[Unit]\nAfter=two.target\n",
        );
        t.write(
            "usr/a-.service.d/10-prefix.conf",
            "[Unit]\nAfter=zero.target\n",
        );
        t.write("usr/service.d/30-all.conf", "[Unit]\nAfter=three.target\n");
        // Same name higher up overrides the vendor's.
        t.write(
            "etc/a-b-c.service.d/20-vendor.conf",
            "[Unit]\nAfter=two-admin.target\n",
        );
        // Same name for a less specific directory but higher up still wins.
        t.write(
            "run/a-b-.service.d/30-all.conf",
            "[Unit]\nAfter=three-run.target\n",
        );
        // Not a .conf file.
        t.write("etc/a-b-c.service.d/README", "[Unit]\nAfter=nope\n");

        let u = l.load_str("a-b-c.service").unwrap();
        let files: Vec<String> = u
            .dropins
            .iter()
            .map(|p| p.strip_prefix(t.path()).unwrap().display().to_string())
            .collect();
        assert_eq!(
            files,
            vec![
                "usr/a-.service.d/10-prefix.conf",
                "etc/a-b-c.service.d/20-vendor.conf",
                "run/a-b-.service.d/30-all.conf"
            ]
        );
        assert_eq!(
            values(&u, "Unit", "After"),
            vec![
                "one.target",
                "zero.target",
                "two-admin.target",
                "three-run.target"
            ]
        );
    }

    #[test]
    fn same_directory_more_specific_wins() {
        let (t, l) = setup();
        t.write("usr/a-b.service", "[Unit]\n");
        t.write("usr/a-.service.d/x.conf", "[Unit]\nDescription=prefix\n");
        t.write("usr/a-b.service.d/x.conf", "[Unit]\nDescription=unit\n");
        assert_eq!(
            l.load_str("a-b.service")
                .unwrap()
                .value("Unit", "Description"),
            Some("unit")
        );
    }

    #[test]
    fn template_dropins_apply_to_instances() {
        let (t, l) = setup();
        t.write("usr/u@.service", "[Service]\nExecStart=/x\n");
        t.write("usr/u@.service.d/a.conf", "[Service]\nEnvironment=A=1\n");
        t.write("etc/u@1.service.d/b.conf", "[Service]\nEnvironment=B=2\n");
        let u = l.load_str("u@1.service").unwrap();
        assert_eq!(u.words("Service", "Environment"), vec!["A=1", "B=2"]);
    }

    #[test]
    fn masked_dropin() {
        let (t, l) = setup();
        t.write("usr/a.service", "[Unit]\n");
        t.write("usr/a.service.d/x.conf", "[Unit]\nDescription=vendor\n");
        t.link("etc/a.service.d/x.conf", "/dev/null");
        let u = l.load_str("a.service").unwrap();
        assert!(u.dropins.is_empty());
        assert_eq!(u.value("Unit", "Description"), None);
    }

    #[test]
    fn list_resets_and_values() {
        let (t, l) = setup();
        t.write(
            "usr/a.service",
            "[Unit]\nAfter=x y\nDescription=old\n[Service]\nRemainAfterExit=yes\n",
        );
        t.write(
            "usr/a.service.d/r.conf",
            "[Unit]\nAfter=\nAfter=z\nDescription=\n",
        );
        let u = l.load_str("a.service").unwrap();
        assert_eq!(u.words("Unit", "After"), vec!["z"]);
        assert_eq!(u.value("Unit", "Description"), None);
        assert_eq!(u.bool("Service", "RemainAfterExit"), Some(true));
        assert_eq!(u.bool("Service", "Nope"), None);
        assert_eq!(u.sections, vec!["Unit", "Service"]);
    }

    #[test]
    fn wants_requires_upholds_dirs() {
        let (t, l) = setup();
        t.write("usr/multi-user.target", "[Unit]\nDescription=Multi-User\n");
        t.link("etc/multi-user.target.wants/sshd.service", "/whatever");
        t.link("usr/multi-user.target.wants/dbus.service", "/whatever");
        t.link("usr/multi-user.target.wants/sshd.service", "/whatever");
        t.write("usr/multi-user.target.requires/basic.target", "");
        t.write("usr/multi-user.target.upholds/up.service", "");
        t.write("usr/multi-user.target.wants/not a unit", "");
        t.write("usr/multi-user.target.wants/tmpl@.service", "");
        let u = l.load_str("multi-user.target").unwrap();
        let s = |v: &[UnitName]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(s(&u.wants_dir), vec!["sshd.service", "dbus.service"]);
        assert_eq!(s(&u.requires_dir), vec!["basic.target"]);
        assert_eq!(s(&u.upholds_dir), vec!["up.service"]);
        assert_eq!(u.warnings.len(), 2, "{:?}", u.warnings);
    }

    #[test]
    fn template_wants_are_instantiated() {
        let (t, l) = setup();
        t.write("usr/user@.service", "[Unit]\n");
        t.write("usr/user@.service.wants/user-runtime-dir@.service", "");
        let u = l.load_str("user@1000.service").unwrap();
        assert_eq!(
            u.wants_dir
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>(),
            vec!["user-runtime-dir@1000.service"]
        );
    }

    #[test]
    fn syntax_warnings_carry_the_file() {
        let (t, l) = setup();
        let f = t.write("usr/a.service", "[Unit]\nbogus\n");
        let u = l.load_str("a.service").unwrap();
        assert_eq!(
            u.warnings,
            vec![FileWarning {
                file: fs::canonicalize(f).unwrap(),
                message: "line 2: missing '=', ignoring line".into()
            }]
        );
    }

    #[test]
    fn unit_file_names() {
        let (t, l) = setup();
        t.write("usr/a.service", "[Unit]\n");
        t.link("etc/b.service", "/dev/null");
        t.write("usr/a.service.d/x.conf", "");
        t.write("usr/README", "");
        let names: Vec<String> = l.unit_file_names().into_iter().collect();
        assert_eq!(names, vec!["a.service", "b.service"]);
    }

    #[test]
    fn unreadable_fragment() {
        let (t, l) = setup();
        // A directory named like a unit is not a fragment.
        fs::create_dir_all(t.path().join("etc/d.service")).unwrap();
        assert_eq!(l.load_str("d.service").unwrap().state, LoadState::NotFound);
    }

    fn names(u: &LoadedUnit) -> Vec<String> {
        u.names.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_unit_loaded_by_its_own_name_knows_its_aliases() {
        let (t, l) = setup();
        let gdm = t.write("usr/gdm.service", "[Unit]\nDescription=GDM\n");
        t.link("etc/display-manager.service", &gdm);
        t.link("usr/zz-other.service", "gdm.service");
        t.write(
            "etc/display-manager.service.d/a.conf",
            "[Unit]\nDescription=by alias\n",
        );
        t.write("usr/zz-other.service.wants/x.service", "");
        t.write("usr/zz-other.service.requires/y.service", "");
        t.write("usr/zz-other.service.upholds/z.service", "");
        let u = l.load_str("gdm.service").unwrap();
        assert_eq!(
            names(&u),
            ["gdm.service", "display-manager.service", "zz-other.service"]
        );
        assert_eq!(u.value("Unit", "Description"), Some("by alias"));
        assert_eq!(u.wants_dir, [UnitName::parse("x.service").unwrap()]);
        assert_eq!(u.requires_dir, [UnitName::parse("y.service").unwrap()]);
        assert_eq!(u.upholds_dir, [UnitName::parse("z.service").unwrap()]);
        // Asked for by an alias, the unit has the same names, the requested one right after its id.
        assert_eq!(
            names(&l.load_str("zz-other.service").unwrap()),
            ["gdm.service", "display-manager.service", "zz-other.service"]
        );
        assert_eq!(
            l.aliases_of(&UnitName::parse("gdm.service").unwrap()),
            [
                UnitName::parse("display-manager.service").unwrap(),
                UnitName::parse("zz-other.service").unwrap()
            ]
        );
    }

    #[test]
    fn an_alias_names_a_unit_found_anywhere_on_the_path() {
        let (t, l) = setup();
        // Relative, and dangling in its own directory: the target is looked up by name.
        t.link("etc/alias1.service", "service1.service");
        t.write("usr/service1.service", "[Unit]\nDescription=one\n");
        let u = l.load_str("alias1.service").unwrap();
        assert_eq!(u.state, LoadState::Loaded);
        assert_eq!(names(&u), ["service1.service", "alias1.service"]);
        assert_eq!(u.value("Unit", "Description"), Some("one"));

        // A link to a file the path hides still loads the unit by name, so the visible file wins.
        let vendor = t.write("usr/service2.service", "[Unit]\nDescription=vendor\n");
        t.write("etc/service2.service", "[Unit]\nDescription=admin\n");
        t.link("run/alias2.service", &vendor);
        let u = l.load_str("alias2.service").unwrap();
        assert_eq!(u.id.to_string(), "service2.service");
        assert_eq!(u.value("Unit", "Description"), Some("admin"));
    }

    #[test]
    fn chains_and_loops_of_aliases() {
        let (t, l) = setup();
        t.write("usr/c.service", "[Unit]\n");
        t.link("etc/b.service", "../usr/c.service");
        t.link("run/a.service", "b.service");
        let u = l.load_str("a.service").unwrap();
        assert_eq!(u.id.to_string(), "c.service");
        assert_eq!(
            names(&l.load_str("c.service").unwrap()),
            ["c.service", "a.service", "b.service"]
        );

        t.link("usr/loop1.service", "loop2.service");
        t.link("usr/loop2.service", "loop1.service");
        let u = l.load_str("loop1.service").unwrap();
        assert_eq!(
            u.state,
            LoadState::Error("loop2.service: too many levels of aliases".into())
        );
        assert_eq!(u.state.as_str(), "error");
    }

    #[test]
    fn a_template_alias_applies_to_every_instance() {
        let (t, l) = setup();
        t.write("usr/bar@.service", "[Service]\nExecStart=/bar %i\n");
        t.link("usr/foo@.service", "bar@.service");
        t.write("etc/foo@.service.d/t.conf", "[Service]\nEnvironment=T=1\n");
        t.write("etc/foo@x.service.d/i.conf", "[Service]\nEnvironment=I=1\n");
        t.write("usr/foo@.service.wants/helper@.service", "");
        let u = l.load_str("bar@x.service").unwrap();
        assert_eq!(names(&u), ["bar@x.service", "foo@x.service"]);
        assert_eq!(u.words("Service", "Environment"), ["I=1", "T=1"]);
        assert_eq!(u.wants_dir, [UnitName::parse("helper@x.service").unwrap()]);
        assert_eq!(
            l.load_str("foo@y.service").unwrap().id.to_string(),
            "bar@y.service"
        );
    }

    #[test]
    fn what_is_not_an_alias() {
        let (t, l) = setup();
        let outside = t.write("elsewhere/some-file", "[Unit]\nDescription=linked\n");
        // Out of the search path: a linked unit file, which keeps its own name.
        t.link("etc/link1.service", &outside);
        let u = l.load_str("link1.service").unwrap();
        assert_eq!(names(&u), ["link1.service"]);
        assert_eq!(u.value("Unit", "Description"), Some("linked"));
        // Even when the file out there has a unit name of its own.
        let named = t.write("elsewhere/other.service", "[Unit]\nDescription=named\n");
        t.link("etc/link2.service", &named);
        let u = l.load_str("link2.service").unwrap();
        assert_eq!(names(&u), ["link2.service"]);
        assert_eq!(u.value("Unit", "Description"), Some("named"));

        // A file in a higher-priority directory hides a link of the same name further down.
        t.write("usr/real.service", "[Unit]\n");
        t.write("etc/hidden.service", "[Unit]\n");
        t.link("usr/hidden.service", "real.service");
        // A plain name can't alias a template.
        t.write("usr/tmpl@.service", "[Unit]\n");
        t.link("usr/plain.service", "tmpl@.service");
        // Nor can a template alias a plain name.
        t.link("usr/tmpl2@.service", "real.service");
        assert_eq!(
            names(&l.load_str("real.service").unwrap()),
            ["real.service"]
        );
        assert_eq!(
            names(&l.load_str("tmpl@a.service").unwrap()),
            ["tmpl@a.service"]
        );
        assert_eq!(
            l.load_str("hidden.service").unwrap().id.to_string(),
            "hidden.service"
        );

        // A relative link to /dev/null masks.
        t.link("etc/masked.service", "../../../../../../../../dev/null");
        t.write("usr/masked.service", "[Unit]\n");
        assert_eq!(
            l.load_str("masked.service").unwrap().state,
            LoadState::Masked
        );
    }

    #[test]
    fn normalize_resolves_dots_lexically() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("/../x")), Path::new("/x"));
    }
}
