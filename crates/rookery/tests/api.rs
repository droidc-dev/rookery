//! The public API droidc compiles against: a contract with droidc, not an ordinary test.
//!
//! droidc consumes rookery as a git dependency pinned by `rev` (`crates/droidc/src/boot.rs` and
//! `gsd.rs`). Everything named here is something droidc calls today, so a refactor that changes a
//! signature or a field breaks this file before it breaks a droidc pin. If this file has to change,
//! the change is a breaking one: coordinate it with droidc (land the matching droidc change together
//! with the rev bump) rather than editing the test to fit.
//!
//! Signatures are asserted with type-annotated bindings; each item also gets a tiny behavioural
//! check, so a function that keeps its signature but stops working is caught too.

use std::path::{Path, PathBuf};

use rookery::loader::{LoadedUnit, Loader};
use rookery::name::NameError;
use rookery::paths::{Scope, SearchPath, UserDirs};

/// A scratch directory unique to this process and test, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("rookery-api-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn tmpfiles_merged_config_signature_and_empty_root() {
    // boot.rs: `rookery::tmpfiles::merged_config(root, true)`.
    let f: fn(&Path, bool) -> String = rookery::tmpfiles::merged_config;
    let root = Scratch::new("tmpfiles");
    assert_eq!(f(&root.0, true), "");
    assert_eq!(f(&root.0, false), "");
}

#[test]
fn paths_types_and_constructors() {
    // gsd.rs: `SearchPath::new(Scope::User, &UserDirs::from_env(), ..)`.
    let scope: Scope = Scope::User;
    let copied = scope; // Scope: Copy
    assert_eq!(scope, copied);

    let from_env: fn() -> UserDirs = UserDirs::from_env;
    let new: fn(Scope, &UserDirs, Option<&str>) -> SearchPath = SearchPath::new;
    let user = from_env();
    let path = new(Scope::User, &user, Some("/a:/b"));
    // `$SYSTEMD_UNIT_PATH` replaces the defaults.
    assert_eq!(path, SearchPath::from_dirs(["/a", "/b"]));
    // And with none it still yields a path.
    let _default: SearchPath = new(Scope::User, &user, None);
}

#[test]
fn search_path_from_dirs_accepts_any_into_pathbuf_and_clones() {
    // gsd.rs: `SearchPath::from_dirs([&units])` with `units: PathBuf`.
    let units = PathBuf::from("/units");
    let by_ref: SearchPath = SearchPath::from_dirs([&units]);
    let by_str: SearchPath = SearchPath::from_dirs(["/units"]);
    let by_vec: SearchPath = SearchPath::from_dirs(vec![units.clone()]);
    assert_eq!(by_ref, by_str);
    assert_eq!(by_ref, by_vec);
    let cloned: SearchPath = by_ref.clone();
    assert_eq!(cloned, by_ref);
}

#[test]
fn loader_loads_a_unit_and_reads_words() {
    // gsd.rs: `Loader::new(self.units.clone()).load_str(..)`, then `.fragment` and `.words(..)`.
    let new: fn(SearchPath) -> Loader = Loader::new;
    let load_str: fn(&Loader, &str) -> Result<LoadedUnit, NameError> = Loader::load_str;
    let words: fn(&LoadedUnit, &str, &str) -> Vec<String> = LoadedUnit::words;

    let dir = Scratch::new("loader");
    std::fs::write(
        dir.0.join("demo.service"),
        "[Unit]\nDescription=demo\n\n[Service]\nExecStart=/bin/true --flag\n",
    )
    .unwrap();

    let loader = new(SearchPath::from_dirs([&dir.0]));
    let unit = load_str(&loader, "demo.service").unwrap();
    let fragment: &Option<PathBuf> = &unit.fragment;
    assert_eq!(
        fragment.as_deref(),
        Some(dir.0.join("demo.service").as_path())
    );
    assert_eq!(
        words(&unit, "Service", "ExecStart"),
        ["/bin/true", "--flag"]
    );
    assert!(words(&unit, "Service", "Nope").is_empty());

    // A unit that is not on the path loads, with no fragment (gsd.rs filters on `fragment.is_some()`).
    let missing = loader.load_str("absent.service").unwrap();
    assert!(missing.fragment.is_none());

    // An invalid name is the error case of the signature.
    let bad: Result<LoadedUnit, NameError> = loader.load_str("no-suffix");
    assert!(bad.is_err());
}
