//! `ferry rm` — delete files on the remote server, the local mirror, and the
//! state record, in one deliberate command.
//!
//! Unlike `push`/`pull`/`sync`, `rm` is destructive by intent: it performs no
//! conflict check and prompts for nothing. Its guards are structural — at least
//! one explicit path is required (there is no "delete everything" mode), paths
//! may not escape the sync roots, and deleting a directory demands
//! `--recursive`.

use crate::commands::walk::{remote_join, safe_arg, walk_local, walk_remote};
use crate::commands::{ExecutionMode, state_path_for};
use crate::config::Config;
use crate::ftp::{Ftp, Remote};
use crate::ignored::Matcher;
use crate::state::StateFile;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::Path;

pub fn run(
    config_path: &Path,
    paths: &[String],
    recursive: bool,
    mode: ExecutionMode,
) -> Result<()> {
    // Primary safety guard: refuse before touching config or the network so a
    // bare `rm` can never wipe anything.
    if paths.is_empty() {
        anyhow::bail!("rm requires at least one path");
    }

    let cfg = Config::load(config_path)?;

    // Validate/normalize every path up front, before opening a connection, so a
    // bad argument fails fast with no side effects.
    let local_root = cfg.paths.local_root.clone();
    let rels: Vec<String> = paths
        .iter()
        .map(|path| safe_arg(&local_root, path))
        .collect::<Result<_>>()?;

    let state_path = state_path_for(&local_root, mode);
    let mut state = StateFile::load_or_default(&state_path)?;
    let matcher = Matcher::new(&cfg.sync.ignore, &local_root)?;

    let mut ftp = Ftp::connect(
        &cfg.connection.host,
        cfg.connection.port,
        &cfg.connection.user,
        &cfg.connection.password,
        cfg.connection.passive,
    )?;

    let mut failed = false;
    for rel in &rels {
        let result = if recursive {
            remove_recursive(&mut ftp, &mut state, &cfg, &local_root, &matcher, rel, mode)
        } else {
            remove_file_target(&mut ftp, &mut state, &cfg, &local_root, rel, mode)
        };
        if let Err(e) = result {
            eprintln!("error removing {rel}: {e:#}");
            failed = true;
        }
    }

    // In apply mode, persist state regardless — deletions that succeeded before
    // a later failure still need their records dropped.
    if mode.should_apply() {
        state.save(&state_path)?;
    }

    if failed {
        anyhow::bail!("rm: one or more paths could not be deleted");
    }
    Ok(())
}

/// Delete a single file target from whichever sides have it, plus its state
/// entry. Errors if the path is a directory (needs `--recursive`) or exists on
/// neither side (a typo the user should see).
fn remove_file_target(
    ftp: &mut Ftp,
    state: &mut StateFile,
    cfg: &Config,
    local_root: &Path,
    rel: &str,
    mode: ExecutionMode,
) -> Result<()> {
    let local_full = local_root.join(rel);
    if local_full.is_dir() {
        anyhow::bail!("refusing directory {rel:?}: pass --recursive");
    }

    let remote_path = remote_join(&cfg.paths.remote_root, rel);
    // SIZE is defined for files, so a successful reply means the file exists.
    let on_remote = ftp.size(&remote_path).is_ok();
    let on_local = local_full.is_file();

    if !on_remote && !on_local {
        // SIZE also fails on directories. If we can list the path it's a
        // remote-only directory — point the user at --recursive rather than
        // claiming it doesn't exist.
        if ftp.list(&remote_path).is_ok() {
            anyhow::bail!("refusing directory {rel:?}: pass --recursive");
        }
        anyhow::bail!("no such file on remote or local: {rel}");
    }

    delete_file(
        ftp,
        state,
        &remote_path,
        &local_full,
        rel,
        on_remote,
        on_local,
        mode,
    )?;
    Ok(())
}

/// Recursively delete a subtree: every file under `rel` on either side, then
/// the emptied directories bottom-up. Directory-removal failures (e.g. a
/// directory still holding ignored local files) are warnings, not errors.
fn remove_recursive(
    ftp: &mut Ftp,
    state: &mut StateFile,
    cfg: &Config,
    local_root: &Path,
    matcher: &Matcher,
    rel: &str,
    mode: ExecutionMode,
) -> Result<()> {
    // Enumerate files on both sides, scoped to this subtree. A remote subtree
    // that doesn't exist is not fatal — the local side may still have files.
    let mut remote_files: BTreeSet<String> = BTreeSet::new();
    let _ = walk_remote(ftp, &cfg.paths.remote_root, rel, &mut remote_files);

    let mut local_files: BTreeSet<String> = BTreeSet::new();
    let local_full = local_root.join(rel);
    if local_full.is_dir() {
        walk_local(local_root, &local_full, matcher, &mut local_files)?;
    } else if local_full.is_file() {
        // `rm --recursive <file>` degrades to a plain file delete.
        local_files.insert(rel.to_string());
    }

    // The folders as well: the file walks above report files only, so a
    // folder holding nothing but empty folders was invisible -- the subtree
    // looked absent and its folders were left behind on the server.
    let mut remote_dirs: BTreeSet<String> = BTreeSet::new();
    if remote_is_dir(ftp, &cfg.paths.remote_root, rel) {
        collect_remote_dirs(ftp, &cfg.paths.remote_root, rel, &mut remote_dirs);
    }
    let mut local_dirs: BTreeSet<String> = BTreeSet::new();
    if local_full.is_dir() {
        collect_local_dirs(&local_full, rel, &mut local_dirs);
    }

    let mut all: BTreeSet<String> = BTreeSet::new();
    all.extend(remote_files.iter().cloned());
    all.extend(local_files.iter().cloned());
    if all.is_empty() && remote_dirs.is_empty() && local_dirs.is_empty() {
        anyhow::bail!("no such directory on remote or local: {rel}");
    }

    // Directory prefixes discovered while deleting files, so we can rmdir them
    // afterward. BTreeSet order puts a parent before its children (the parent
    // is a shorter prefix), so reverse iteration removes deepest-first.
    let mut dirs: BTreeSet<String> = BTreeSet::new();

    for f in &all {
        let on_remote = remote_files.contains(f);
        let on_local = local_files.contains(f);
        let remote_path = remote_join(&cfg.paths.remote_root, f);
        let local_file = local_root.join(f);
        delete_file(
            ftp,
            state,
            &remote_path,
            &local_file,
            f,
            on_remote,
            on_local,
            mode,
        )?;
        collect_dirs_at_or_below(f, rel, &mut dirs);
    }
    // A folder that held files on the server is a server folder too.
    for f in &remote_files {
        collect_dirs_at_or_below(f, rel, &mut remote_dirs);
    }
    dirs.extend(remote_dirs.iter().cloned());
    dirs.extend(local_dirs.iter().cloned());

    for d in dirs.iter().rev() {
        if mode.is_dry_run() {
            println!("would remove dir {d}/");
            continue;
        }

        // Only ask the server to remove folders it has; a local-only empty
        // folder would otherwise print a spurious warning.
        let remote_dir = remote_join(&cfg.paths.remote_root, d);
        let remote_ok = remote_dirs.contains(d)
            && match ftp.rmdir(&remote_dir) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("warning: could not remove remote dir {d}/: {e:#}");
                    false
                }
            };
        let local_dir = local_root.join(d);
        let local_ok = if local_dir.is_dir() {
            match std::fs::remove_dir(&local_dir) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("warning: could not remove local dir {d}/: {e:#}");
                    false
                }
            }
        } else {
            false
        };
        if remote_ok || local_ok {
            println!("removed dir {d}/");
        }
    }

    Ok(())
}

/// Whether `rel` names a real (non-symlink) directory on the server: its parent
/// lists it as one. Asking the parent avoids trusting `LIST <path>`, which some
/// servers answer with an empty success for a missing path and others with the
/// entry itself for a file.
fn remote_is_dir<R: Remote + ?Sized>(ftp: &mut R, remote_root: &str, rel: &str) -> bool {
    let (parent_rel, leaf) = match rel.rsplit_once('/') {
        Some((p, l)) => (p, l),
        None => ("", rel),
    };
    let parent = remote_join(remote_root, parent_rel);
    let Ok(entries) = ftp.list_dir(&parent) else {
        return false;
    };
    entries
        .iter()
        .any(|e| e.is_dir && !e.is_symlink && entry_leaf(&e.name) == leaf)
}

/// Every directory at or below `rel` on the server (`rel` included), empty or
/// not. Symlinked directories are never followed. A folder that will not list
/// is kept (its removal will warn) but not descended into.
fn collect_remote_dirs<R: Remote + ?Sized>(
    ftp: &mut R,
    remote_root: &str,
    rel: &str,
    out: &mut BTreeSet<String>,
) {
    out.insert(rel.to_string());
    let Ok(entries) = ftp.list_dir(&remote_join(remote_root, rel)) else {
        return;
    };
    for e in entries {
        if !e.is_dir || e.is_symlink {
            continue;
        }
        let name = entry_leaf(&e.name);
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        collect_remote_dirs(ftp, remote_root, &format!("{rel}/{name}"), out);
    }
}

/// Every directory at or below the local `full` path (named by `rel`), empty
/// or not. Symlinks are not followed.
fn collect_local_dirs(full: &Path, rel: &str, out: &mut BTreeSet<String>) {
    out.insert(rel.to_string());
    let Ok(read) = std::fs::read_dir(full) else {
        return;
    };
    for entry in read.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        collect_local_dirs(&entry.path(), &format!("{rel}/{name}"), out);
    }
}

/// The last path segment of a LIST entry name: servers send either the bare
/// name or the full path.
fn entry_leaf(name: &str) -> &str {
    name.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// Delete one file from the sides indicated by `on_remote`/`on_local`, drop its
/// state entry, and print the result. The caller guarantees at least one side.
// Paths and presence are independent for each side, so keep them explicit.
#[allow(clippy::too_many_arguments)]
fn delete_file(
    ftp: &mut Ftp,
    state: &mut StateFile,
    remote_path: &str,
    local_full: &Path,
    rel: &str,
    on_remote: bool,
    on_local: bool,
    mode: ExecutionMode,
) -> Result<()> {
    if mode.is_dry_run() {
        println!("would delete ({}) {rel}", sides_label(on_remote, on_local));
        return Ok(());
    }

    if on_remote {
        ftp.rm(remote_path)
            .with_context(|| format!("deleting remote {remote_path}"))?;
    }
    if on_local {
        std::fs::remove_file(local_full)
            .with_context(|| format!("deleting local {}", local_full.display()))?;
    }
    state.files.remove(rel);
    println!("deleted ({}) {rel}", sides_label(on_remote, on_local));
    Ok(())
}

fn sides_label(remote: bool, local: bool) -> &'static str {
    match (remote, local) {
        (true, true) => "remote+local",
        (true, false) => "remote",
        (false, true) => "local",
        (false, false) => unreachable!("caller guarantees at least one side"),
    }
}

/// Collect every directory prefix of file path `f` that lies at or below the
/// deleted root `rel`. Ancestors above `rel` are never included — we only clean
/// up directories we actually emptied. `rel` is trailing-slash-free (guaranteed
/// by `safe_rel`).
fn collect_dirs_at_or_below(f: &str, rel: &str, dirs: &mut BTreeSet<String>) {
    let mut parts: Vec<&str> = f.split('/').collect();
    parts.pop(); // drop the filename
    let mut acc = String::new();
    let below_prefix = format!("{rel}/");
    for part in parts {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        if acc == rel || acc.starts_with(&below_prefix) {
            dirs.insert(acc.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(f: &str, rel: &str) -> Vec<String> {
        let mut set = BTreeSet::new();
        collect_dirs_at_or_below(f, rel, &mut set);
        set.into_iter().collect()
    }

    #[test]
    fn collects_root_and_nested_dirs_but_not_ancestors() {
        // Deleting under "src/old": we clean up src/old and src/old/sub, never
        // the ancestor "src".
        assert_eq!(
            dirs("src/old/sub/a.html", "src/old"),
            vec!["src/old", "src/old/sub"]
        );
    }

    #[test]
    fn file_directly_in_root_collects_only_root() {
        assert_eq!(dirs("src/old/a.html", "src/old"), vec!["src/old"]);
    }

    #[test]
    fn single_file_target_collects_no_dirs() {
        assert!(dirs("notes.txt", "notes.txt").is_empty());
    }
}

#[cfg(test)]
mod empty_dir_tests {
    use super::*;
    use crate::ftp::Entry;
    use std::collections::HashMap;

    /// A fake server: directory path -> its entries (name, is_dir, is_symlink).
    struct Tree(HashMap<String, Vec<(&'static str, bool, bool)>>);

    impl Remote for Tree {
        fn list_dir(&mut self, dir: &str) -> Result<Vec<Entry>> {
            let key = dir.trim_end_matches('/');
            let key = if key.is_empty() { "/" } else { key };
            let entries = self
                .0
                .get(key)
                .ok_or_else(|| anyhow::anyhow!("550 {dir}"))?;
            Ok(entries
                .iter()
                .map(|&(name, is_dir, is_symlink)| Entry {
                    name: name.to_string(),
                    is_dir,
                    is_symlink,
                    size: 0,
                    modified: chrono::Utc::now(),
                })
                .collect())
        }
        fn file_size(&mut self, _path: &str) -> Result<u64> {
            anyhow::bail!("not a file")
        }
    }

    fn tree() -> Tree {
        Tree(HashMap::from([
            (
                "/".to_string(),
                vec![
                    ("old", true, false),
                    ("notes.txt", false, false),
                    ("link", true, true),
                ],
            ),
            (
                "/old".to_string(),
                vec![("boards", true, false), ("people", true, false)],
            ),
            ("/old/boards".to_string(), vec![]),
            // A server that sends full paths in LIST.
            (
                "/old/people".to_string(),
                vec![("/old/people/a", true, false)],
            ),
            ("/old/people/a".to_string(), vec![]),
        ]))
    }

    #[test]
    fn empty_remote_folders_are_found_bottom_up() {
        // players/tramane/priests2 on 3k.org, 2026-12-16: 48 empty folders
        // survived rm --recursive because the walk only saw files.
        let mut t = tree();
        assert!(remote_is_dir(&mut t, "/", "old"));
        let mut dirs = BTreeSet::new();
        collect_remote_dirs(&mut t, "/", "old", &mut dirs);
        let order: Vec<_> = dirs.iter().rev().cloned().collect();
        assert_eq!(
            order,
            vec!["old/people/a", "old/people", "old/boards", "old"]
        );
    }

    #[test]
    fn files_symlinks_and_missing_paths_are_not_folders() {
        let mut t = tree();
        assert!(!remote_is_dir(&mut t, "/", "notes.txt"));
        assert!(!remote_is_dir(&mut t, "/", "link"));
        assert!(!remote_is_dir(&mut t, "/", "gone"));
        assert!(!remote_is_dir(&mut t, "/", "missing/deeper"));
    }

    #[test]
    fn local_folders_include_empty_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("old/a/b")).unwrap();
        std::fs::create_dir_all(dir.path().join("old/c")).unwrap();
        let mut out = BTreeSet::new();
        collect_local_dirs(&dir.path().join("old"), "old", &mut out);
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec!["old", "old/a", "old/a/b", "old/c"]
        );
    }
}
