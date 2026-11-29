//! Third-party dependency changes a release has to follow.
//!
//! A crate's own directory is not the only place its users' build can move: a
//! requirement in the root manifest's `[workspace.dependencies]`, or a locked
//! version in `Cargo.lock`, reaches every crate that publishes a dependency
//! on that package. This module names those crates, so `release` can bump
//! them even though no file under `crates/` changed.

use std::collections::BTreeMap;

use toml_edit::{DocumentMut, Item};

use crate::git::git;
use crate::graph::Node;
use crate::version::read;

/// How each kind of third-party change is reported to the user.
const WORKSPACE_REQUIREMENT: &str = "a workspace dependency requirement changed";
const LOCKED_VERSION: &str = "a locked dependency version changed";

/// The packages whose third-party dependencies changed since `base`, each with
/// why.
pub fn changes(root: &std::path::Path, nodes: &[Node], base: &str) -> Result<BTreeMap<String, String>, String> {
    let mut changed = BTreeMap::new();
    let users = |name: &str, why: &str| -> Vec<(String, String)> {
        nodes
            .iter()
            .filter(|node| publishes(node, name))
            .map(|node| (node.name.clone(), format!("{why} since {base}")))
            .collect()
    };
    for (name, why) in workspace_requirements(root, base)? {
        changed.extend(users(&name, &why));
    }
    for (name, why) in locked_versions(root, base)? {
        changed.extend(users(&name, &why));
    }
    Ok(changed)
}

/// Whether a crate's published dependencies name `name`, either directly or
/// through `workspace = true`.
fn publishes(node: &Node, name: &str) -> bool {
    let Ok(text) = read(&node.manifest) else {
        return false;
    };
    let Ok(document) = text.parse::<DocumentMut>() else {
        return false;
    };
    ["dependencies", "build-dependencies"].iter().any(|section| {
        document.get(section).and_then(Item::as_table_like).is_some_and(|table| table.contains_key(name))
    }) || document.get("target").and_then(Item::as_table_like).is_some_and(|targets| {
        targets.iter().any(|(_, target)| {
            target
                .as_table_like()
                .and_then(|target| target.get("dependencies"))
                .and_then(Item::as_table_like)
                .is_some_and(|dependencies| dependencies.contains_key(name))
        })
    })
}

/// The names in the root manifest's `[workspace.dependencies]` whose
/// requirement moved since `base`.
fn workspace_requirements(root: &std::path::Path, base: &str) -> Result<Vec<(String, String)>, String> {
    let before = git(root, &["show", &format!("{base}:Cargo.toml")]).unwrap_or_default();
    let after = read(&root.join("Cargo.toml"))?;
    let (before, after) = (requirements(&before)?, requirements(&after)?);
    Ok(after
        .iter()
        .filter(|(name, requirement)| before.get(*name) != Some(requirement))
        .map(|(name, _)| (name.clone(), WORKSPACE_REQUIREMENT.to_string()))
        .collect())
}

/// Every `[workspace.dependencies]` name and its version requirement.
fn requirements(manifest: &str) -> Result<BTreeMap<String, String>, String> {
    let document: DocumentMut = manifest.parse().map_err(|error| format!("Cargo.toml: {error}"))?;
    let Some(table) = document["workspace"]["dependencies"].as_table_like() else {
        return Ok(BTreeMap::new());
    };
    Ok(table
        .iter()
        .filter_map(|(name, entry)| {
            let requirement = match entry.as_table_like().and_then(|item| item.get("version")) {
                Some(version) => version.as_str()?.to_string(),
                None => entry.as_str()?.to_string(),
            };
            Some((name.to_string(), requirement))
        })
        .collect())
}

/// The third-party packages whose locked version moved since `base`.
fn locked_versions(root: &std::path::Path, base: &str) -> Result<Vec<(String, String)>, String> {
    let before = git(root, &["show", &format!("{base}:Cargo.lock")]).unwrap_or_default();
    let after = read(&root.join("Cargo.lock"))?;
    let (before, after) = (locked(&before)?, locked(&after)?);
    Ok(after
        .iter()
        .filter(|(name, version)| before.get(*name).is_some_and(|old| old != *version))
        .map(|(name, _)| (name.clone(), LOCKED_VERSION.to_string()))
        .collect())
}

/// Every locked package name and version, skipping the workspace's own crates,
/// whose versions the release moves itself.
fn locked(lockfile: &str) -> Result<BTreeMap<String, String>, String> {
    let document: DocumentMut = lockfile.parse().map_err(|error| format!("Cargo.lock: {error}"))?;
    let Some(packages) = document["package"].as_array_of_tables() else {
        return Ok(BTreeMap::new());
    };
    Ok(packages
        .iter()
        .filter(|package| package.get("source").is_some())
        .filter_map(|package| {
            Some((package.get("name")?.as_str()?.to_string(), package.get("version")?.as_str()?.to_string()))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Node;

    struct Fixture {
        root: std::path::PathBuf,
    }

    impl Fixture {
        /// A repository with one crate that depends on `wasmtime`, committed as
        /// `base`, so a later change is what this module has to notice.
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("xtask-deps-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("crates/kardia-hmr/src")).unwrap();
            std::fs::write(root.join("crates/kardia-hmr/src/lib.rs"), "").unwrap();
            std::fs::write(
                root.join("crates/kardia-hmr/Cargo.toml"),
                "[package]\nname = \"kardia-hmr\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nwasmtime = { workspace = true }\n",
            )
            .unwrap();
            std::fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/kardia-hmr\"]\nresolver = \"3\"\nrust-version = \"1.97\"\n\n\
                 [workspace.dependencies]\nwasmtime = { version = \"43\" }\n",
            )
            .unwrap();
            std::fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"wasmtime\"\nversion = \"43.0.2\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            )
            .unwrap();
            for args in [
                vec!["init", "--quiet"],
                vec!["config", "user.name", "xtask"],
                vec!["config", "user.email", "xtask@example.com"],
                vec!["add", "."],
                vec!["commit", "--quiet", "-m", "base"],
            ] {
                crate::git::git(&root, &args).unwrap();
            }
            Self { root }
        }

        fn write(&self, path: &str, contents: &str) {
            std::fs::write(self.root.join(path), contents).unwrap();
        }

        fn nodes(&self) -> Vec<Node> {
            vec![Node {
                name: "kardia-hmr".into(),
                manifest: self.root.join("crates/kardia-hmr/Cargo.toml"),
                edges: Vec::new(),
            }]
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn releases_a_crate_when_its_workspace_requirement_moves() {
        let fixture = Fixture::new("requirement");
        fixture.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/kardia-hmr\"]\nresolver = \"3\"\nrust-version = \"1.97\"\n\n\
             [workspace.dependencies]\nwasmtime = { version = \"51\" }\n",
        );
        let changed = changes(&fixture.root, &fixture.nodes(), "HEAD").unwrap();
        assert_eq!(changed.keys().collect::<Vec<_>>(), ["kardia-hmr"]);
        assert!(changed["kardia-hmr"].contains(WORKSPACE_REQUIREMENT), "{}", changed["kardia-hmr"]);
    }

    #[test]
    fn releases_a_crate_when_a_locked_version_moves() {
        let fixture = Fixture::new("locked");
        fixture.write(
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"wasmtime\"\nversion = \"51.0.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let changed = changes(&fixture.root, &fixture.nodes(), "HEAD").unwrap();
        assert_eq!(changed.keys().collect::<Vec<_>>(), ["kardia-hmr"]);
        assert!(changed["kardia-hmr"].contains(LOCKED_VERSION), "{}", changed["kardia-hmr"]);
    }

    #[test]
    fn ignores_a_crate_that_does_not_depend_on_the_package() {
        let fixture = Fixture::new("unrelated");
        fixture.write(
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"wasmtime\"\nversion = \"43.0.2\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
             [[package]]\nname = \"syn\"\nversion = \"3.0.10\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let changed = changes(&fixture.root, &fixture.nodes(), "HEAD").unwrap();
        assert!(changed.is_empty(), "syn is new and nothing depends on it: {changed:?}");
    }

    #[test]
    fn changes_nothing_when_no_dependency_moved() {
        let fixture = Fixture::new("still");
        fixture.write("crates/kardia-hmr/src/lib.rs", "// edited\n");
        let changed = changes(&fixture.root, &fixture.nodes(), "HEAD").unwrap();
        assert!(changed.is_empty(), "{changed:?}");
    }
}
