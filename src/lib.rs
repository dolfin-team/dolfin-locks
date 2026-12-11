//! On-disk import locks (`cli-imports-todos.md` P0): one dir per import,
//! `.dolfin/imports/<slug>/`, holding `lock.json`, `interface.json`,
//! `turtle.ttl` and `closure.ttl` as exported from Agrafe. Shared by radeau,
//! its plugins and the native dolfin-lsp; native only (std::fs): never a
//! dependency of a wasm crate.
//! [`load_package_locked`] is the one way to load a package with its locks.
//!
//! Missing or stale locks never abort: they become warnings and the import is
//! left out, so its prefixes fail to resolve as they would without any lock.

use std::fs;
use std::path::{Path, PathBuf};

use rowl::ast::ImportDecl;
use rowl::package::{self, ImportedOntology, Package, PackageError};

pub use glossary_ir::artifact_hash;
use glossary_ir::GlossaryDoc;

/// One readable lock dir.
pub struct LockedImport {
    pub iri: String,
    /// The manifest version the lock was made for.
    pub requested_version: Option<String>,
    /// The artifact's own version (the release version for a release source);
    /// the one `artifact_hash` covers.
    pub version: Option<String>,
    pub interface: GlossaryDoc,
    pub turtle: PathBuf,
    pub closure: PathBuf,
}

/// Every readable lock under `root/.dolfin/imports/`, plus warnings for the
/// dirs skipped and the hand-edited ones (hash mismatch, still returned).
/// No `.dolfin/imports` dir: nothing, silently.
pub fn read_import_locks(root: &Path) -> (Vec<LockedImport>, Vec<String>) {
    let (mut locks, mut warnings) = (Vec::new(), Vec::new());
    let Ok(entries) = fs::read_dir(root.join(".dolfin/imports")) else {
        return (locks, warnings);
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for dir in dirs {
        match read_lock(&dir) {
            Ok((lock, hash_ok)) => {
                if !hash_ok {
                    warnings.push(format!(
                        "import lock {} ({}): artifact_hash mismatch, files were edited by hand; re-export the lock from Agrafe",
                        dir.display(),
                        lock.iri
                    ));
                }
                locks.push(lock);
            }
            Err(e) => warnings.push(format!("import lock {} skipped: {e}", dir.display())),
        }
    }
    (locks, warnings)
}

/// The lock in `dir`, and whether its recomputed hash matches `artifact_hash`.
fn read_lock(dir: &Path) -> Result<(LockedImport, bool), String> {
    let read = |name: &str| fs::read_to_string(dir.join(name)).map_err(|e| format!("{name}: {e}"));
    let lock: serde_json::Value =
        serde_json::from_str(&read("lock.json")?).map_err(|e| format!("lock.json: {e}"))?;
    let field = |k: &str| lock.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let iri = field("iri").ok_or("lock.json: missing \"iri\"")?;
    let (requested_version, version) = (field("requested_version"), field("version"));
    let interface_json = read("interface.json")?;
    let (turtle, closure) = (read("turtle.ttl")?, read("closure.ttl")?);
    let interface: GlossaryDoc =
        serde_json::from_str(&interface_json).map_err(|e| format!("interface.json: {e}"))?;
    let hash = artifact_hash(&iri, version.as_deref(), &turtle, &interface_json, &closure);
    let hash_ok = field("artifact_hash").as_deref() == Some(hash.as_str());
    let lock = LockedImport {
        iri,
        requested_version,
        version,
        interface,
        turtle: dir.join("turtle.ttl"),
        closure: dir.join("closure.ttl"),
    };
    Ok((lock, hash_ok))
}

/// The `import` lines of `root/package.dlf`; none when it is missing or does
/// not parse (loading the package reports that).
pub fn manifest_imports(root: &Path) -> Vec<ImportDecl> {
    fs::read_to_string(root.join("package.dlf"))
        .ok()
        .and_then(|s| rowl::parser::parse_package(&s).ok())
        .map(|m| m.imports)
        .unwrap_or_default()
}

/// Match the manifest's `import` lines with `locks` (on IRI, then on version
/// when the manifest requests one) and convert the matches.
pub fn resolve_imports(
    decls: &[ImportDecl],
    locks: &[LockedImport],
) -> (Vec<ImportedOntology>, Vec<String>) {
    let (matched, warnings) = match_locks(decls, locks);
    let imports = matched
        .into_iter()
        .map(|l| glossary_ir::import::imported_ontology(&l.iri, l.requested_version.as_deref(), &l.interface))
        .collect();
    (imports, warnings)
}

/// The locks of [`resolve_imports`], unconverted, in manifest order.
pub fn match_locks<'a>(
    decls: &[ImportDecl],
    locks: &'a [LockedImport],
) -> (Vec<&'a LockedImport>, Vec<String>) {
    let (mut imports, mut warnings) = (Vec::new(), Vec::new());
    for decl in decls {
        let same_iri: Vec<&LockedImport> = locks.iter().filter(|l| l.iri == decl.iri).collect();
        let matched = same_iri.iter().find(|l| {
            decl.version.is_none()
                || decl.version == l.requested_version
                || decl.version == l.version
        });
        match (matched, same_iri.first()) {
            (Some(l), _) => imports.push(*l),
            (None, Some(l)) => warnings.push(format!(
                "import <{}>: manifest requests version {}, but the lock is for {}; export the import lock from Agrafe into .dolfin/imports/",
                decl.iri,
                decl.version.as_deref().unwrap_or("-"),
                l.version.as_deref().or(l.requested_version.as_deref()).unwrap_or("no version")
            )),
            (None, None) => warnings.push(format!(
                "import <{}>: no lock in .dolfin/imports/; export the import lock from Agrafe",
                decl.iri
            )),
        }
    }
    for l in locks.iter().filter(|l| !decls.iter().any(|d| d.iri == l.iri)) {
        warnings.push(format!("import lock for <{}> has no `import` line in package.dlf; ignored", l.iri));
    }
    (imports, warnings)
}

/// [`load_package_locked`], plus the locks the manifest's `import` lines
/// matched (owned, manifest order, each once). Lock warnings go to stderr
/// once, before the load result.
pub fn load_package_with_locks(path: &Path) -> Result<(Package, Vec<LockedImport>), Box<PackageError>> {
    let (locks, mut warnings) = read_import_locks(path);
    let decls = manifest_imports(path);
    let (imports, more) = resolve_imports(&decls, &locks);
    warnings.extend(more);
    for w in warnings {
        eprintln!("warning: {w}");
    }
    // Same matching as `resolve_imports` (its warnings, already printed, are
    // dropped). Indices first: the borrows end before `locks` is moved.
    let picked: Vec<usize> = match_locks(&decls, &locks)
        .0
        .iter()
        .map(|m| locks.iter().position(|l| std::ptr::eq(l, *m)).expect("match_locks borrows from locks"))
        .collect();
    let mut slots: Vec<Option<LockedImport>> = locks.into_iter().map(Some).collect();
    // `take` keeps one copy when `package.dlf` imports the same lock twice;
    // otherwise `build --with-imports` reports a false slug collision.
    let owned = picked.into_iter().filter_map(|i| slots[i].take()).collect();
    package::load_package_with_imports(path, &imports).map(|p| (p, owned))
}

/// [`package::load_package`] with the package's on-disk import locks. Lock
/// warnings go to stderr before the load result.
pub fn load_package_locked(path: &Path) -> Result<Package, Box<PackageError>> {
    load_package_with_locks(path).map(|(p, _)| p)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/imports_lock")
    }

    #[test]
    fn load_package_locked_resolves_locked_import() {
        // radeau's fixture: main.dlf uses `hr:Employee` from the locked import.
        // The placeholder artifact_hash gives a mismatch warning only; the lock is kept.
        let root = fixture();
        let pkg = super::load_package_locked(&root).expect("locked load");
        assert_eq!(pkg.imports.len(), 1);
        assert_eq!(pkg.imports[0].iri, "http://acme.com/hr");
        // Without locks the prefix does not resolve (what the plugins did before).
        assert!(rowl::package::load_package(&root).is_err());
    }

    #[test]
    fn match_locks_pairs_manifest_with_fixture_lock() {
        let root = fixture();
        let (locks, _warn) = super::read_import_locks(&root);
        assert_eq!(locks.len(), 1);
        assert_eq!(locks[0].iri, "http://acme.com/hr");
        let decls = super::manifest_imports(&root);
        let (matched, warnings) = super::match_locks(&decls, &locks);
        assert_eq!(matched.len(), 1);
        assert!(warnings.is_empty(), "{warnings:?}");
        // No manifest imports: the lock is reported as unused.
        let (matched, warnings) = super::match_locks(&[], &locks);
        assert!(matched.is_empty());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn artifact_hash_is_glossary_ir_impl() {
        // One impl: the re-export must equal glossary_ir's (guards against a copy).
        assert_eq!(
            super::artifact_hash("urn:x", None, "a", "b", "c"),
            glossary_ir::artifact_hash("urn:x", None, "a", "b", "c")
        );
    }
}
