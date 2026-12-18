//! Git operations powered by `git2` (libgit2).
//!
//! Cloning and fetching go through git2, and every remote branch is mirrored
//! as a local branch so force-push detection covers all of them: one `--all`
//! bundle per sync captures every rewritten tip before any ref moves.
//! Two steps shell out to the `git` binary: writing the force-push backup
//! (libgit2 has no `git bundle` API) and the post-fetch working-tree refresh
//! (`git reset --hard`; libgit2's forced checkout breaks when a path changes
//! type between commits, e.g. a regular file becoming a symlink). Everything
//! network-related is git2.

use std::path::Path;
use std::process::Command;

use git2::{
    Cred, CredentialType, Direction, FetchOptions, ObjectFormat, Oid, Repository,
    RepositoryInitOptions, RemoteCallbacks,
};
use tokio::sync::broadcast;

use crate::db::{Repo, SyncResult, now_secs};
use crate::progress::Hub;

/// Run a `git` command. Used only for `git bundle`, which git2 cannot create.
fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("`git {}` failed: {}", args.join(" "), stderr))
    }
}

/// Basic sanity checks so a submitted URL can never be interpreted as a git
/// option or smuggle shell metacharacters.
pub fn validate_repo_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Repository URL is required.".into());
    }
    if url.starts_with('-') {
        return Err("Invalid repository URL.".into());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Invalid repository URL.".into());
    }
    if url.len() > 2048 {
        return Err("Repository URL is too long.".into());
    }
    Ok(())
}

/// Best-effort human name for a repo URL (`…/my-repo.git` -> `my-repo`).
pub fn repo_name_from_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let last = url.rsplit('/').next().unwrap_or(url);
    let last = last.rsplit(':').next().unwrap_or(last);
    let name = last.trim_end_matches(".git");
    if name.is_empty() {
        "repo".to_string()
    } else {
        name.to_string()
    }
}

pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "repo".to_string()
    } else {
        cleaned
    }
}


fn error_result(repo: &Repo, error: String) -> SyncResult {
    SyncResult {
        status: "error".to_string(),
        error,
        branch: repo.branch.clone(),
        remote_oid: repo.last_remote_oid.clone(),
        backup: String::new(),
    }
}

/// `true` when `ancestor` is an ancestor of `descendant` (fast-forward possible).
fn is_ancestor(repo: &Repository, ancestor: Oid, descendant: Oid) -> bool {
    repo.graph_descendant_of(descendant, ancestor).unwrap_or(false)
}

fn detect_branch(repo: &Repository) -> String {
    // refs/remotes/origin/HEAD names the default branch; find_reference it,
    // since head() resolves symbolic refs to their target.
    if let Ok(head) = repo.find_reference("refs/remotes/origin/HEAD") {
        if let Ok(Some(target)) = head.symbolic_target() {
            if let Some(branch) = target.strip_prefix("refs/remotes/origin/") {
                if !branch.is_empty() {
                    return branch.to_string();
                }
            }
        }
    }
    if let Ok(head) = repo.find_reference("HEAD") {
        if let Ok(Some(target)) = head.symbolic_target() {
            if let Some(branch) = target.strip_prefix("refs/heads/") {
                if !branch.is_empty() {
                    return branch.to_string();
                }
            }
        }
    }
    "main".to_string()
}

/// Refspec that mirrors every remote branch and forces remote-tracking updates,
/// so a remote force-push is reflected locally.
const FETCH_REFSPEC: &str = "+refs/heads/*:refs/remotes/origin/*";

/// Every remote branch tip: `(branch, tip)` for each `refs/remotes/origin/*`
/// ref. The symbolic `origin/HEAD` pointer is skipped.
fn remote_branch_tips(repo: &Repository) -> Result<Vec<(String, Oid)>, String> {
    let mut tips = Vec::new();
    let mut refs = repo
        .references()
        .map_err(|e| format!("failed to list refs: {e}"))?;
    while let Some(r) = refs.next() {
        let r = r.map_err(|e| format!("failed to list refs: {e}"))?;
        let Ok(name) = r.name() else { continue };
        let Some(branch) = name.strip_prefix("refs/remotes/origin/") else {
            continue;
        };
        if branch.is_empty() || branch == "HEAD" {
            continue;
        }
        if let Ok(obj) = r.peel(git2::ObjectType::Commit) {
            tips.push((branch.to_string(), obj.id()));
        }
    }
    Ok(tips)
}

/// Branch names available on the remote (from the mirror's remote-tracking
/// refs), sorted. Empty when the repo isn't cloned yet or can't be opened.
pub fn remote_branch_names(repo_path: &Path) -> Vec<String> {
    let grepo = match Repository::open(repo_path) {
        Ok(g) => g,
        Err(_) => return Vec::new(),
    };
    let mut names = match remote_branch_tips(&grepo) {
        Ok(tips) => tips.into_iter().map(|(name, _)| name).collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// Branches whose remote tip is not a fast-forward of the locally mirrored
/// tip, i.e. their history was rewritten on the remote. The local branch tip
/// is the record of what the last successful sync mirrored, so no extra state
/// is needed. A branch without a local counterpart is new: nothing to protect.
fn force_pushed_branches(repo: &Repository, tips: &[(String, Oid)]) -> Vec<String> {
    let mut out = Vec::new();
    for (branch, tip) in tips {
        let Ok(local) = repo.refname_to_id(&format!("refs/heads/{branch}")) else {
            continue;
        };
        if local != *tip && !is_ancestor(repo, local, *tip) {
            out.push(branch.clone());
        }
    }
    out
}

/// Move every local branch onto its remote tip, creating branches that don't
/// exist yet. Refs only; the working tree is synced separately for the
/// tracked branch. Refs are updated after any bundle has been written, so a
/// rewritten tip is always captured first.
fn mirror_branches(repo: &Repository, tips: &[(String, Oid)]) -> Result<(), String> {
    for (branch, tip) in tips {
        repo.reference(
            &format!("refs/heads/{branch}"),
            *tip,
            true,
            "githoarder: mirror branch",
        )
        .map_err(|e| format!("failed to mirror branch '{branch}': {e}"))?;
    }
    Ok(())
}

/// Remote callbacks that hand git2 the user's stored git credentials when a
/// host asks for HTTP basic auth. Without saved credentials no callback is
/// installed and git2 falls back to its default behaviour.
fn credential_callbacks(creds: Option<(&str, &str)>) -> RemoteCallbacks<'static> {
    let mut callbacks = RemoteCallbacks::new();
    if let Some((username, secret)) = creds {
        let username = username.to_string();
        let secret = secret.to_string();
        callbacks.credentials(move |_url, _username_from_url, allowed| {
            if allowed.contains(CredentialType::USER_PASS_PLAINTEXT) {
                Cred::userpass_plaintext(&username, &secret)
            } else {
                Cred::default()
            }
        });
    }
    callbacks
}

/// Credential callbacks plus live transfer progress (throttled inside the hub).
fn transfer_callbacks(
    creds: Option<(&str, &str)>,
    hub: &Hub,
    events: &broadcast::Sender<()>,
    repo_id: i64,
) -> RemoteCallbacks<'static> {
    let mut callbacks = credential_callbacks(creds);
    let hub = hub.clone();
    let events = events.clone();
    callbacks.transfer_progress(move |progress| {
        if hub.sample(
            repo_id,
            progress.indexed_objects(),
            progress.total_objects(),
            progress.indexed_deltas(),
            progress.total_deltas(),
        ) {
            let _ = events.send(());
        }
        // Returning false cancels the transfer; never do that.
        true
    });
    callbacks
}

/// Clone the repository and record its default branch + current tip.
///
/// init + fetch rather than `RepoBuilder::clone`: libgit2's clone never
/// invokes the progress callback, so the UI would show nothing during a
/// slow clone.
fn clone_and_track(
    repo: &Repo,
    path: &Path,
    creds: Option<(&str, &str)>,
    hub: &Hub,
    events: &broadcast::Sender<()>,
) -> SyncResult {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return error_result(repo, format!("cannot create clone directory: {e}"));
        }
    }
    let mut grepo = match Repository::init(path) {
        Ok(r) => r,
        Err(e) => return error_result(repo, format!("cannot create clone directory: {e}")),
    };

    // libgit2 refuses to fetch a remote whose object format differs from the
    // local repo's, so probe the format first and re-init when the remote
    // uses sha256. The probe connects with the user's credentials so private
    // repos work too.
    let object_format = {
        let mut remote = match grepo.remote_anonymous(&repo.url) {
            Ok(r) => r,
            Err(e) => return error_result(repo, format!("clone failed: {e}")),
        };
        let mut conn = match remote.connect_auth(
            Direction::Fetch,
            Some(credential_callbacks(creds)),
            None,
        ) {
            Ok(c) => c,
            Err(e) => return error_result(repo, format!("clone failed: {e}")),
        };
        match conn.remote().object_format() {
            Ok(f) => f,
            Err(e) => return error_result(repo, format!("clone failed: {e}")),
        }
    };

    if object_format == ObjectFormat::Sha256 {
        drop(grepo);
        if let Err(e) = std::fs::remove_dir_all(path) {
            return error_result(repo, format!("cannot create clone directory: {e}"));
        }
        let mut init_opts = RepositoryInitOptions::new();
        init_opts.object_format(ObjectFormat::Sha256);
        grepo = match Repository::init_opts(path, &init_opts) {
            Ok(r) => r,
            Err(e) => return error_result(repo, format!("cannot create clone directory: {e}")),
        };
    }

    let mut remote = match grepo.remote("origin", &repo.url) {
        Ok(r) => r,
        Err(e) => return error_result(repo, format!("clone failed: {e}")),
    };
    let callbacks = transfer_callbacks(creds, hub, events, repo.id);
    let mut fetch_opts = FetchOptions::new();
    fetch_opts.remote_callbacks(callbacks);
    if let Err(e) = remote.fetch(&[FETCH_REFSPEC], Some(&mut fetch_opts), None) {
        return error_result(repo, format!("clone failed: {e}"));
    }
    // Mirror git clone's bookkeeping: record the advertised HEAD symref.
    let branch = remote
        .default_branch()
        .ok()
        .and_then(|b| {
            let name = String::from_utf8_lossy(&b).into_owned();
            name.strip_prefix("refs/heads/").map(str::to_owned)
        })
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "main".to_string());
    let _ = grepo.reference_symbolic(
        "refs/remotes/origin/HEAD",
        &format!("refs/remotes/origin/{branch}"),
        true,
        "githoarder: clone default branch",
    );
    // Best effort: the next sync repairs anything that fails.
    if repo.branch_scope == "all" {
        if let Ok(tips) = remote_branch_tips(&grepo) {
            let _ = mirror_branches(&grepo, &tips);
        }
    }
    let remote_ref = format!("refs/remotes/origin/{branch}");
    // Keep the Oid itself: re-parsing the hex string would have to know the
    // object format (Oid::from_str only accepts sha1).
    let oid = grepo.refname_to_id(&remote_ref).ok();
    // The checkout git clone would normally perform.
    if let Some(oid) = oid {
        if let Err(e) = reset_local(&grepo, path, &branch, oid) {
            return error_result(repo, format!("clone checkout failed: {e}"));
        }
    }
    SyncResult {
        status: "cloned".to_string(),
        error: String::new(),
        branch,
        remote_oid: oid.map(|o| o.to_string()).unwrap_or_default(),
        backup: String::new(),
    }
}

/// Write a `git bundle` of the current repository state into `backups_dir`.
/// git2 has no bundle API, so this is the one place we invoke the git binary.
fn create_bundle(repo_path: &Path, backups_dir: &Path, repo_name: &str) -> Result<String, String> {
    std::fs::create_dir_all(backups_dir).map_err(|e| format!("cannot create backups dir: {e}"))?;
    let file_name = format!("{}_{}.bundle", sanitize(repo_name), now_secs());
    let bundle_path = backups_dir.join(file_name);
    // Bundle every ref so any commits about to be orphaned by the rewrite survive.
    run_git(
        &["bundle", "create", &bundle_path.to_string_lossy(), "--all"],
        Some(repo_path),
    )?;
    let meta = std::fs::metadata(&bundle_path).map_err(|e| format!("bundle not created: {e}"))?;
    if meta.len() == 0 {
        return Err("bundle file is empty".into());
    }
    // Best-effort integrity check; never fail the sync over it.
    let _ = run_git(
        &["bundle", "verify", &bundle_path.to_string_lossy()],
        Some(repo_path),
    );
    Ok(bundle_path.to_string_lossy().to_string())
}

/// Export the current HEAD of the local mirror as a zip, the "Download ZIP"
/// equivalent from GitHub. Generated on demand, so it always reflects the
/// last synced state. Raw bytes, hence not `run_git` (which is text-oriented).
pub fn archive_zip(repo_path: &Path) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .args(["archive", "--format=zip", "HEAD"])
        .current_dir(repo_path)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("git archive failed: {stderr}"));
    }
    if out.stdout.is_empty() {
        return Err("git archive produced no output".into());
    }
    Ok(out.stdout)
}

/// Move the local mirror onto `oid`: update the branch ref, re-attach HEAD and
/// refresh index + working tree, the equivalent of `git reset --hard`.
///
/// The ref moves go through git2; the working-tree refresh shells out to the
/// git binary on purpose: libgit2's forced checkout fails with EEXIST when a
/// path changes type between commits (e.g. a regular file becoming a symlink)
/// or collides with a leftover working-tree file, while `git reset --hard`
/// handles every transition. The mirror is disposable, so discarding local
/// state here is safe and intended.
fn reset_local(repo: &Repository, path: &Path, branch: &str, oid: Oid) -> Result<(), String> {
    repo.reference(&format!("refs/heads/{branch}"), oid, true, "githoarder: sync")
        .map_err(|e| format!("failed to update branch ref: {e}"))?;
    repo.set_head(&format!("refs/heads/{branch}"))
        .map_err(|e| format!("failed to set HEAD: {e}"))?;
    run_git(&["reset", "--hard", &oid.to_string()], Some(path))
        .map_err(|e| format!("failed to update working tree: {e}"))?;
    Ok(())
}

/// Perform one sync of a repository. Never panics; failures come back as an
/// `error` status so the scanner can record and retry them.
pub fn sync_repo(
    repo: &Repo,
    backups_dir: &Path,
    creds: Option<(&str, &str)>,
    hub: &Hub,
    events: &broadcast::Sender<()>,
) -> SyncResult {
    let path = Path::new(&repo.path);
    hub.clear(repo.id);

    if !path.join(".git").exists() {
        return clone_and_track(repo, path, creds, hub, events);
    }

    let grepo = match Repository::open(path) {
        Ok(r) => r,
        Err(e) => return error_result(repo, format!("cannot open local clone: {e}")),
    };

    {
        let mut remote = match grepo.find_remote("origin") {
            Ok(r) => r,
            Err(e) => return error_result(repo, format!("cannot find remote 'origin': {e}")),
        };
        let callbacks = transfer_callbacks(creds, hub, events, repo.id);
        let mut fetch_opts = FetchOptions::new();
        fetch_opts.remote_callbacks(callbacks);
        if let Err(e) = remote.fetch(&[FETCH_REFSPEC], Some(&mut fetch_opts), None) {
            return error_result(repo, format!("fetch failed: {e}"));
        }
    }

    // "specific" follows the user's pick; every other scope the default branch.
    let default_branch = if repo.branch.is_empty() {
        detect_branch(&grepo)
    } else {
        repo.branch.clone()
    };
    let branch = if repo.branch_scope == "specific" && !repo.branch_name.is_empty() {
        repo.branch_name.clone()
    } else {
        default_branch.clone()
    };

    let remote_ref = format!("refs/remotes/origin/{branch}");
    let new_oid = match grepo.refname_to_id(&remote_ref) {
        Ok(oid) => oid,
        Err(_) => {
            return error_result(
                repo,
                format!("could not resolve remote branch '{branch}' after fetch"),
            )
        }
    };


    let tips = if repo.branch_scope == "all" {
        match remote_branch_tips(&grepo) {
            Ok(tips) => tips,
            Err(e) => return error_result(repo, e),
        }
    } else {
        vec![(branch.clone(), new_oid)]
    };

    // Bundle every ref before any of them move: a rewritten tip would be orphaned.
    let mut backup = String::new();
    if !force_pushed_branches(&grepo, &tips).is_empty() {
        match create_bundle(path, backups_dir, &repo.name) {
            Ok(p) => backup = p,
            Err(e) => {
                return error_result(repo, format!("force-push detected but backup failed: {e}"))
            }
        }
    }

    if let Err(e) = mirror_branches(&grepo, &tips) {
        return error_result(repo, format!("failed to mirror branches: {e}"));
    }
    if let Err(e) = reset_local(&grepo, path, &branch, new_oid) {
        return error_result(repo, format!("reset failed: {e}"));
    }

    SyncResult {
        status: if backup.is_empty() { "ok" } else { "force_push" }.to_string(),
        error: String::new(),
        // Report the default branch: record_sync_result writes this to
        // repos.branch, which must stay the default for scope fallbacks.
        branch: default_branch,
        remote_oid: new_oid.to_string(),
        backup,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sync with throwaway progress plumbing (tests never watch the ws feed).
    fn sync_now(repo_row: &Repo, backups: &Path) -> SyncResult {
        let (tx, _rx) = tokio::sync::broadcast::channel(8);
        sync_repo(repo_row, backups, None, &Hub::default(), &tx)
    }

    /// The transfer callback must feed the live progress hub: long clones show
    /// a progress bar instead of a frozen page, and that bar needs samples.
    #[test]
    fn clone_feeds_the_live_progress_hub() {
        let base =
            std::env::temp_dir().join(format!("githoarder-progress-test-{}", std::process::id()));
        let src = base.join("src");
        let mirror = base.join("mirror");
        let backups = base.join("backups");
        for d in [&src, &mirror, &backups] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        let git = |args: &[&str]| run_git(args, Some(&src)).unwrap();
        git(&["init", "-q", "-b", "main"]);
        // Enough objects that the indexer reports progress while receiving.
        for i in 0..200 {
            std::fs::write(src.join(format!("f{i}.txt")), format!("content {i}")).unwrap();
        }
        git(&["-c", "user.name=GitHoarder Test", "-c", "user.email=test@githoarder.local", "add", "-A"]);
        git(&[
            "-c",
            "user.name=GitHoarder Test",
            "-c",
            "user.email=test@githoarder.local",
            "commit",
            "-qm",
            "big",
        ]);

        let repo_row = Repo {
            id: 1,
            owner_id: 1,
            url: src.to_string_lossy().to_string(),
            name: "progress-test".to_string(),
            path: mirror.to_string_lossy().to_string(),
            branch: String::new(),
            interval_secs: 3600,
            last_remote_oid: String::new(),
            last_sync_at: None,
            last_status: String::new(),
            last_error: String::new(),
            last_backup: String::new(),
            enabled: true,
            created_at: 0,
            credential_id: None,
            branch_scope: "all".to_string(),
            branch_name: String::new(),
        };
        let hub = Hub::default();
        let (tx, _rx) = tokio::sync::broadcast::channel(8);
        let res = sync_repo(&repo_row, &backups, None, &hub, &tx);
        assert_eq!(res.status, "cloned", "clone failed: {}", res.error);
        let clone_saw = hub.get(repo_row.id).is_some();
        if let Some(p) = hub.get(repo_row.id) {
            eprintln!(
                "clone sample: pct={} {}/{} phase={} lines={}",
                p.pct, p.current, p.total, p.phase, p.lines.len()
            );
        }
        // Second sync takes the fetch path; give the remote a new commit so
        // there is something to download, and it must report progress too.
        std::fs::write(src.join("new.txt"), "new").unwrap();
        git(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "-A"]);
        git(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "y"]);
        let hub2 = Hub::default();
        let (tx2, _rx2) = tokio::sync::broadcast::channel(8);
        let res2 = sync_repo(&repo_row, &backups, None, &hub2, &tx2);
        assert_eq!(res2.status, "ok", "fetch failed: {}", res2.error);
        let fetch_saw = hub2.get(repo_row.id).is_some();
        eprintln!("progress fired; clone: {clone_saw}, fetch: {fetch_saw}");
        assert!(fetch_saw, "fetch progress never reached the hub");
        assert!(clone_saw, "transfer progress never reached the hub");
        for d in [&src, &mirror, &backups] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Regression test for the EEXIST failure libgit2's forced checkout hits
    /// when upstream turns a regular file into a symlink: the branch ref is
    /// already moved while index + working tree are stale. `reset_local` must
    /// reconcile them without error.
    #[test]
    fn reset_local_replaces_regular_file_with_symlink() {
        let dir =
            std::env::temp_dir().join(format!("githoarder-reset-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.as_path();
        let git = |args: &[&str]| run_git(args, Some(p)).unwrap();
        let commit = |msg: &str| {
            git(&[
                "-c",
                "user.name=GitHoarder Test",
                "-c",
                "user.email=test@githoarder.local",
                "commit",
                "-qm",
                msg,
            ])
        };

        // Commit 1: CLAUDE.md is a regular file. Commit 2: it becomes a symlink.
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(p.join("CLAUDE.md"), "real file").unwrap();
        git(&["add", "-A"]);
        commit("one");
        std::fs::remove_file(p.join("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink("AGENTS.md", p.join("CLAUDE.md")).unwrap();
        git(&["add", "-A"]);
        commit("two");

        // Recreate the state a failed libgit2 checkout leaves behind: HEAD and
        // the branch already point at the symlink commit, but index and
        // working tree still reflect the regular-file commit.
        let old = git(&["rev-parse", "HEAD~1"]);
        let new = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "--detach", &old]);
        git(&["branch", "-f", "main", &new]);
        git(&["symbolic-ref", "HEAD", "refs/heads/main"]);

        let grepo = Repository::open(p).unwrap();
        reset_local(&grepo, p, "main", Oid::from_str(&new).unwrap()).unwrap();

        let meta = std::fs::symlink_metadata(p.join("CLAUDE.md")).unwrap();
        assert!(meta.file_type().is_symlink(), "CLAUDE.md should be a symlink now");
        assert_eq!(git(&["status", "--porcelain"]), "", "working tree should be clean");

        std::fs::remove_dir_all(p).ok();
    }

    /// Every remote branch must be mirrored as a local branch. A fast-forward
    /// on a secondary branch needs no bundle; a rewrite of that branch is
    /// bundled (old tip included) before its ref moves.
    #[test]
    fn mirrors_all_branches_and_bundles_secondary_force_push() {
        let base =
            std::env::temp_dir().join(format!("githoarder-branch-test-{}", std::process::id()));
        let src = base.join("src");
        let mirror = base.join("mirror");
        let backups = base.join("backups");
        for d in [&src, &mirror, &backups] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        let git = |args: &[&str]| run_git(args, Some(&src)).unwrap();
        let commit = |msg: &str| {
            git(&[
                "-c",
                "user.name=GitHoarder Test",
                "-c",
                "user.email=test@githoarder.local",
                "commit",
                "-qm",
                msg,
            ])
        };
        let repo_row = Repo {
            id: 1,
            owner_id: 1,
            url: src.to_string_lossy().to_string(),
            name: "branch-test".to_string(),
            path: mirror.to_string_lossy().to_string(),
            branch: String::new(),
            interval_secs: 3600,
            last_remote_oid: String::new(),
            last_sync_at: None,
            last_status: String::new(),
            last_error: String::new(),
            last_backup: String::new(),
            enabled: true,
            created_at: 0,
            credential_id: None,
            branch_scope: "all".to_string(),
            branch_name: String::new(),
        };
        let oid = |s: &str| Oid::from_str(s).unwrap();

        // Source repo: main with one commit, then a feature branch on top.
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(src.join("a.txt"), "a").unwrap();
        git(&["add", "-A"]);
        commit("main");
        let main_oid = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(src.join("b.txt"), "b").unwrap();
        git(&["add", "-A"]);
        commit("feature");
        let feature_v1 = git(&["rev-parse", "HEAD"]);
        // A real remote's HEAD sits on its default branch; the clone picks
        // the tracked branch from there.
        git(&["checkout", "-q", "main"]);

        // First sync clones and mirrors both branches locally.
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "cloned", "first sync should clone: {}", res.error);
        assert_eq!(res.branch, "main");
        let grepo = Repository::open(&mirror).unwrap();
        assert_eq!(grepo.refname_to_id("refs/heads/main").unwrap(), oid(&main_oid));
        assert_eq!(
            grepo.refname_to_id("refs/heads/feature").unwrap(),
            oid(&feature_v1),
            "secondary branch should be mirrored at clone time"
        );

        // Fast-forward on the secondary branch: no bundle may be created.
        git(&["checkout", "-q", "feature"]);
        std::fs::write(src.join("c.txt"), "c").unwrap();
        git(&["add", "-A"]);
        commit("feature 2");
        let feature_v2 = git(&["rev-parse", "HEAD"]);
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "ok", "fast-forward should stay ok: {}", res.error);
        assert_eq!(
            std::fs::read_dir(&backups).unwrap().count(),
            0,
            "a fast-forward must not create a bundle"
        );
        let grepo = Repository::open(&mirror).unwrap();
        assert_eq!(
            grepo.refname_to_id("refs/heads/feature").unwrap(),
            oid(&feature_v2)
        );

        // Rewrite the secondary branch on the source: the sync must bundle the
        // old tip before moving the ref.
        git(&["reset", "--hard", "main"]);
        let res = sync_now(&repo_row, &backups);
        assert_eq!(
            res.status, "force_push",
            "a rewrite on a secondary branch must be detected: {}", res.error
        );
        let bundles: Vec<_> = std::fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(bundles.len(), 1, "exactly one bundle per force-push sync");
        let heads = run_git(&["bundle", "list-heads", &bundles[0].to_string_lossy()], None).unwrap();
        assert!(
            heads.contains(&feature_v2),
            "the rewritten-away tip must survive in the bundle"
        );
        let grepo = Repository::open(&mirror).unwrap();
        let main_now = oid(&git(&["rev-parse", "main"]));
        assert_eq!(
            grepo.refname_to_id("refs/heads/feature").unwrap(),
            main_now,
            "the mirror should track the rewritten branch"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    /// With the "specific" scope the chosen branch is mirrored and checked
    /// out, and its rewrites are bundled like any protected branch.
    #[test]
    fn specific_scope_tracks_and_protects_the_chosen_branch() {
        let base =
            std::env::temp_dir().join(format!("githoarder-specific-test-{}", std::process::id()));
        let src = base.join("src");
        let mirror = base.join("mirror");
        let backups = base.join("backups");
        for d in [&src, &mirror, &backups] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        let git = |args: &[&str]| run_git(args, Some(&src)).unwrap();
        let commit = |msg: &str| {
            git(&[
                "-c",
                "user.name=GitHoarder Test",
                "-c",
                "user.email=test@githoarder.local",
                "commit",
                "-qm",
                msg,
            ])
        };
        let repo_row = Repo {
            id: 1,
            owner_id: 1,
            url: src.to_string_lossy().to_string(),
            name: "specific-test".to_string(),
            path: mirror.to_string_lossy().to_string(),
            branch: String::new(),
            interval_secs: 3600,
            last_remote_oid: String::new(),
            last_sync_at: None,
            last_status: String::new(),
            last_error: String::new(),
            last_backup: String::new(),
            enabled: true,
            created_at: 0,
            credential_id: None,
            branch_scope: "specific".to_string(),
            branch_name: "feature".to_string(),
        };
        let oid = |s: &str| Oid::from_str(s).unwrap();

        // Source: main with one commit, feature on top; HEAD back on main.
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(src.join("a.txt"), "a").unwrap();
        git(&["add", "-A"]);
        commit("main");
        let main_oid = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(src.join("b.txt"), "b").unwrap();
        git(&["add", "-A"]);
        commit("feature");
        let feature_v1 = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "main"]);

        // Clone: the worktree starts on the default branch.
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "cloned", "{}", res.error);
        let grepo = Repository::open(&mirror).unwrap();
        assert_eq!(grepo.refname_to_id("refs/heads/main").unwrap(), oid(&main_oid));

        // Next sync tracks the chosen branch: mirrored and checked out.
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "ok", "{}", res.error);
        let grepo = Repository::open(&mirror).unwrap();
        assert_eq!(
            grepo.refname_to_id("refs/heads/feature").unwrap(),
            oid(&feature_v1),
            "the chosen branch must be mirrored"
        );
        assert!(
            mirror.join("b.txt").exists(),
            "the worktree must follow the chosen branch"
        );

        // Rewrite the chosen branch on the source: bundled before the ref moves.
        git(&["checkout", "-q", "feature"]);
        git(&["reset", "--hard", "main"]);
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "force_push", "{}", res.error);
        let bundles: Vec<_> = std::fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(bundles.len(), 1);
        let heads =
            run_git(&["bundle", "list-heads", &bundles[0].to_string_lossy()], None).unwrap();
        assert!(
            heads.contains(&feature_v1),
            "the rewritten-away tip must survive in the bundle"
        );
        let grepo = Repository::open(&mirror).unwrap();
        assert_eq!(
            grepo.refname_to_id("refs/heads/feature").unwrap(),
            oid(&main_oid),
            "the mirror must track the rewritten branch"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    /// With the default-branch scope only the tracked branch is mirrored, and
    /// rewrites of secondary branches stay unnoticed and unbundled.
    #[test]
    fn default_scope_ignores_secondary_branches() {
        let base =
            std::env::temp_dir().join(format!("githoarder-scope-test-{}", std::process::id()));
        let src = base.join("src");
        let mirror = base.join("mirror");
        let backups = base.join("backups");
        for d in [&src, &mirror, &backups] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        let git = |args: &[&str]| run_git(args, Some(&src)).unwrap();
        let commit = |msg: &str| {
            git(&[
                "-c",
                "user.name=GitHoarder Test",
                "-c",
                "user.email=test@githoarder.local",
                "commit",
                "-qm",
                msg,
            ])
        };
        let repo_row = Repo {
            id: 1,
            owner_id: 1,
            url: src.to_string_lossy().to_string(),
            name: "scope-test".to_string(),
            path: mirror.to_string_lossy().to_string(),
            branch: String::new(),
            interval_secs: 3600,
            last_remote_oid: String::new(),
            last_sync_at: None,
            last_status: String::new(),
            last_error: String::new(),
            last_backup: String::new(),
            enabled: true,
            created_at: 0,
            credential_id: None,
            branch_scope: "default".to_string(),
            branch_name: String::new(),
        };

        // Source repo: main with one commit, then a feature branch on top.
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(src.join("a.txt"), "a").unwrap();
        git(&["add", "-A"]);
        commit("main");
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(src.join("b.txt"), "b").unwrap();
        git(&["add", "-A"]);
        commit("feature");
        git(&["checkout", "-q", "main"]);

        // Clone with the default-branch scope: only the tracked branch exists.
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "cloned", "{}", res.error);
        let grepo = Repository::open(&mirror).unwrap();
        assert!(grepo.refname_to_id("refs/heads/main").is_ok());
        assert!(
            grepo.refname_to_id("refs/heads/feature").is_err(),
            "secondary branches must not be mirrored with the default scope"
        );

        // Rewrite the secondary branch: must stay unnoticed and unbundled.
        git(&["checkout", "-q", "feature"]);
        git(&["reset", "--hard", "main"]);
        let res = sync_now(&repo_row, &backups);
        assert_eq!(res.status, "ok", "{}", res.error);
        assert_eq!(
            std::fs::read_dir(&backups).unwrap().count(),
            0,
            "secondary rewrites must not create bundles with the default scope"
        );
        let grepo = Repository::open(&mirror).unwrap();
        assert!(grepo.refname_to_id("refs/heads/feature").is_err());

        std::fs::remove_dir_all(&base).ok();
    }
}
