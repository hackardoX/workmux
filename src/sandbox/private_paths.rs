//! Guest-private path overlays for sandboxes (Lima and containers).
//!
//! The project is mounted read-write into the Linux guest at the same path as
//! on the host, so platform-specific artifacts (e.g. `node_modules` native
//! binaries) would be shared between macOS and Linux. `sandbox.private_paths`
//! mounts a guest-private directory over each matching path so the guest keeps
//! its own copy and the host copy is left untouched.
//!
//! Patterns are expanded once on the host by [`expand_private_paths`]; each
//! backend then mounts its own backing directory over the returned targets.

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// Validate a `private_paths` entry.
///
/// Entries are relative to the worktree root. `*` is allowed in the parent
/// part, and a single `**` component matches any depth (zero or more
/// directories). Text after `**` and the final component must be literal.
pub fn validate_private_path(entry: &str) -> Result<()> {
    if entry.is_empty() || entry.starts_with('/') || entry.ends_with('/') {
        bail!("private_paths: '{entry}' must be a non-empty relative path");
    }
    if !entry
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '*'))
    {
        bail!("private_paths: '{entry}' may only contain [A-Za-z0-9._-/*]");
    }
    let parts: Vec<&str> = entry.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        bail!("private_paths: '{entry}' must not contain empty, '.' or '..' components");
    }
    if matches!(parts[0], ".git" | ".workmux") {
        bail!("private_paths: '{entry}' must not be under .git or .workmux");
    }
    if parts[parts.len() - 1].contains('*') {
        bail!("private_paths: '{entry}': globs are only allowed in the parent path");
    }
    if parts.iter().any(|p| p.contains("**") && *p != "**") {
        bail!("private_paths: '{entry}': '**' must be a whole path component");
    }
    let stars = parts.iter().filter(|p| **p == "**").count();
    if stars > 1 {
        bail!("private_paths: '{entry}': at most one '**' is allowed");
    }
    if let Some(i) = parts.iter().position(|p| *p == "**")
        && parts[i + 1..].iter().any(|p| p.contains('*'))
    {
        bail!("private_paths: '{entry}': components after '**' must be literal");
    }
    Ok(())
}

/// Expand `entries` under `root` into the concrete directories to overlay.
///
/// The parent part is matched against existing real directories (symlinks are
/// never followed); `*` and `**` skip `.git`, `node_modules` and the leaf name.
/// Nothing is created: a final component that does not exist is skipped. A
/// target that exists but is a symlink or not a directory is an error. The
/// result is sorted and unique.
pub fn expand_private_paths(root: &Path, entries: &[String]) -> Result<Vec<PathBuf>> {
    fn subdirs(dir: &Path, leaf: &str) -> Vec<(String, PathBuf)> {
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        read.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(name, _)| ![".git", "node_modules", leaf].contains(&name.as_str()))
            .collect()
    }

    fn walk(dir: &Path, segs: &[&str], leaf: &str, out: &mut Vec<PathBuf>) {
        let Some((seg, rest)) = segs.split_first() else {
            out.push(dir.to_path_buf());
            return;
        };
        if *seg == "**" {
            walk(dir, rest, leaf, out);
            for (_, path) in subdirs(dir, leaf) {
                walk(&path, segs, leaf, out);
            }
        } else if seg.contains('*') {
            if let Ok(pattern) = glob::Pattern::new(seg) {
                for (name, path) in subdirs(dir, leaf) {
                    if pattern.matches(&name) {
                        walk(&path, rest, leaf, out);
                    }
                }
            }
        } else {
            let path = dir.join(seg);
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                walk(&path, rest, leaf, out);
            }
        }
    }

    let mut targets = Vec::new();
    for entry in entries {
        let (parent, leaf) = entry.rsplit_once('/').unwrap_or(("", entry));
        let segs: Vec<&str> = parent.split('/').filter(|s| !s.is_empty()).collect();
        let mut parents = Vec::new();
        walk(root, &segs, leaf, &mut parents);
        for parent in parents {
            let target = parent.join(leaf);
            match std::fs::symlink_metadata(&target) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!(
                    "private_paths: {} exists but is not a real directory",
                    target.display()
                ),
                Err(_) => continue,
            }
            targets.push(target);
        }
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

/// Build a shell prefix that bind-mounts a VM-local directory over each of
/// `targets` (from [`expand_private_paths`]). Fails closed: any error aborts
/// the session before the user command runs.
pub fn lima_overlay_script(targets: &[PathBuf]) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    let mut s = String::from(concat!(
        "_wm_private() { ",
        "[ -L \"$1\" ] && { echo \"workmux: refusing symlink $1\" >&2; return 1; }; ",
        "_t=$(cd \"$1\" && pwd -P) || return 1; ",
        "_s=\"$HOME/.cache/workmux/private/$(printf %s \"$_t\" | md5sum | cut -d' ' -f1)\"; ",
        "mkdir -p \"$_s\" && { mountpoint -q \"$_t\" || sudo mount --bind \"$_s\" \"$_t\"; }; }; ",
    ));
    for target in targets {
        s.push_str(&format!(
            "_wm_private '{}' || exit 1; ",
            crate::shell::shell_escape(&target.to_string_lossy())
        ));
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_entries() {
        for e in [
            "node_modules",
            "web/node_modules",
            "web/packages/*/node_modules",
            "web/**/node_modules",
            "**/dist",
            "a/**/b/c",
        ] {
            assert!(validate_private_path(e).is_ok(), "{e}");
        }
    }

    #[test]
    fn rejects_invalid_entries() {
        for e in [
            "",
            "/abs",
            "a/",
            "../x",
            "a/../x",
            "a//b",
            "./x",
            ".git/x",
            ".workmux",
            "a/*",
            "a b",
            "a;b",
            "$HOME/x",
            "a'b",
            "a/**/b/*/c",
            "**/**/x",
            "a**/x",
            "a/**",
        ] {
            assert!(validate_private_path(e).is_err(), "{e}");
        }
    }

    fn expand(entries: &[&str], dirs: &[&str]) -> (tempfile::TempDir, Result<Vec<String>>) {
        let tmp = tempfile::tempdir().unwrap();
        for d in dirs {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
        }
        let entries: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
        let res = expand_private_paths(tmp.path(), &entries).map(|v| {
            v.iter()
                .map(|p| p.strip_prefix(tmp.path()).unwrap().display().to_string())
                .collect()
        });
        (tmp, res)
    }

    #[test]
    fn missing_leaf_is_skipped_and_not_created() {
        let (tmp, res) = expand(&["node_modules", "*/nm"], &["a"]);
        assert!(res.unwrap().is_empty());
        assert!(!tmp.path().join("node_modules").exists());
        assert!(!tmp.path().join("a/nm").exists());
    }

    #[test]
    fn existing_literal_leaf_is_matched() {
        let (_tmp, res) = expand(&["node_modules"], &["node_modules"]);
        assert_eq!(res.unwrap(), ["node_modules"]);
    }

    #[test]
    fn single_star_matches_existing_parents_only() {
        let (tmp, res) = expand(&["web/*/nm"], &["web/a/nm", "web/b/nm", "other"]);
        assert_eq!(res.unwrap(), ["web/a/nm", "web/b/nm"]);
        assert!(!tmp.path().join("other/nm").exists());
    }

    #[test]
    fn double_star_matches_any_depth_and_skips_node_modules_and_git() {
        let (_tmp, res) = expand(
            &["web/**/node_modules"],
            &[
                "web/node_modules",
                "web/a/node_modules",
                "web/b/c/node_modules",
                "web/b/node_modules",
                "web/node_modules/x",
                "web/.git/y",
                "other",
            ],
        );
        assert_eq!(
            res.unwrap(),
            [
                "web/a/node_modules",
                "web/b/c/node_modules",
                "web/b/node_modules",
                "web/node_modules"
            ]
        );
    }

    #[test]
    fn double_star_with_literal_suffix_requires_it() {
        let (_tmp, res) = expand(
            &["**/packages/dist"],
            &["a/packages/dist", "c/packages", "b"],
        );
        assert_eq!(res.unwrap(), ["a/packages/dist"]);
    }

    #[test]
    fn overlapping_entries_are_deduplicated() {
        let (_tmp, res) = expand(
            &["node_modules", "*/node_modules", "**/node_modules"],
            &["a/node_modules", "node_modules"],
        );
        assert_eq!(res.unwrap(), ["a/node_modules", "node_modules"]);
    }

    #[test]
    fn symlinked_target_is_rejected_and_symlinked_parent_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("real")).unwrap();
        std::os::unix::fs::symlink("/tmp", tmp.path().join("node_modules")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("real"), tmp.path().join("link")).unwrap();
        assert!(expand_private_paths(tmp.path(), &["node_modules".into()]).is_err());
        let res = expand_private_paths(tmp.path(), &["*/x".into()]).unwrap();
        assert!(res.is_empty());
    }

    #[test]
    fn empty_targets_yield_no_script() {
        assert!(lima_overlay_script(&[]).is_none());
    }

    #[test]
    fn script_mounts_each_target_with_sudo_and_escapes_quotes() {
        let s = lima_overlay_script(&[PathBuf::from("/r/it's/node_modules")]).unwrap();
        assert!(s.contains("sudo mount --bind"));
        assert!(s.contains("_wm_private '/r/it'\\''s/node_modules' || exit 1; "));
    }

    #[test]
    fn script_overlays_each_target_and_fails_closed_on_symlink() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let write = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let log = tmp.path().join("log");
        write("sudo", &format!("echo \"$@\" >> {}", log.display()));
        write("mountpoint", "exit 1");
        let root = tmp.path().join("wt");
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::create_dir_all(root.join("a/nm")).unwrap();
        let targets = expand_private_paths(&root, &["node_modules".into(), "a/nm".into()]).unwrap();
        let run = |script: &str| {
            Command::new("sh")
                .args(["-c", script])
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                )
                .env("HOME", tmp.path())
                .status()
                .unwrap()
                .code()
                .unwrap()
        };
        assert_eq!(run(&lima_overlay_script(&targets).unwrap()), 0);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        std::fs::remove_dir(root.join("node_modules")).unwrap();
        std::os::unix::fs::symlink("/tmp", root.join("node_modules")).unwrap();
        assert_ne!(run(&lima_overlay_script(&targets).unwrap()), 0);
    }
}
