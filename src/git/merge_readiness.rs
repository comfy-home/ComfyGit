// Copyright © 2026 ComfyHome™
// All rights reserved.
//
// Licensed under the ComfyGit License v1.2
//
// For details, see the LICENSE file in the repository root.

use std::{thread, time::Duration};

use crate::{
    forge::ForgeKind,
    git::{
        GitCancellation, current_branch_with_cancel, fetch_configured_remotes,
        run_git_checked_with_cancel, run_git_with_cancel, switch_to_existing_branch_after_merge,
    },
};
use anyhow::{Context, Result, bail};

const POST_MERGE_SYNC_STASH_MESSAGE: &str = "comfygit: auto-stash before post-merge sync";

pub(crate) const MERGEABILITY_PENDING_RETRY_SECONDS: u64 = 5;
pub(crate) const MERGEABILITY_PENDING_MAX_RETRIES: u32 = 11;

/// Waits for forge merge checks only while the remote reports a pending state (e.g. GitLab `checking`).
/// Any other non-mergeable result fails immediately (conflicts, blocked, etc.).
pub(crate) fn ensure_pull_request_mergeable(
    repo_root: &str,
    forge: ForgeKind,
    pr_number: u64,
) -> Result<()> {
    for attempt in 0..=MERGEABILITY_PENDING_MAX_RETRIES {
        if attempt > 0 {
            eprintln!(
                "Remote merge checks still in progress; retrying in {} seconds (attempt {}/{})...",
                MERGEABILITY_PENDING_RETRY_SECONDS,
                attempt + 1,
                MERGEABILITY_PENDING_MAX_RETRIES + 1
            );
            thread::sleep(Duration::from_secs(MERGEABILITY_PENDING_RETRY_SECONDS));
        }

        let status = forge.fetch_mergeability(repo_root, pr_number)?;
        if status.is_mergeable() {
            return Ok(());
        }
        if !status.is_pending() {
            bail!(
                "{}",
                format_non_mergeable_pull_request_error(
                    forge,
                    repo_root,
                    pr_number,
                    &status.mergeable,
                    &status.merge_state_status,
                )
            );
        }
        if attempt == MERGEABILITY_PENDING_MAX_RETRIES {
            bail!(
                "{}",
                format_non_mergeable_pull_request_error(
                    forge,
                    repo_root,
                    pr_number,
                    &status.mergeable,
                    &status.merge_state_status,
                )
            );
        }
    }

    unreachable!("mergeability retry loop always returns or bails")
}

/// After a successful MR/PR merge: check out the integration target and fast-forward from remote.
pub(crate) fn finish_after_pull_request_merge(
    repo_root: &str,
    target_branch: &str,
    cancel: Option<GitCancellation>,
) -> Result<()> {
    switch_to_existing_branch_after_merge(repo_root, target_branch).with_context(|| {
        format!("failed to switch to target branch '{target_branch}' after merge")
    })?;
    // Fetch before sync: after a remote merge, the local remote-tracking refs
    // are stale. `git pull --ff-only` fetches from the upstream remote, but if
    // the merge happened on a different remote (e.g. GitLab merge but upstream
    // is GitHub), the merge commit won't be visible without an explicit fetch
    // from the correct remote first.
    println!("Syncing from remote...");
    println!();
    // Fetch only ComfyGit-configured remotes rather than `git fetch --all`:
    // extra remotes that ComfyGit does not manage (e.g. a local VM remote that
    // may be offline) must not abort the post-merge sync when unreachable.
    let configured_remotes = crate::workflow::cli_sync::configured_remote_specs_for_repo(repo_root);
    let fetched_remotes = fetch_configured_remotes(repo_root, &configured_remotes, cancel.clone())?;
    sync_current_branch(repo_root, &fetched_remotes, cancel)?;
    Ok(())
}

pub(crate) fn sync_current_branch(
    repo_root: &str,
    fetched_remotes: &[String],
    cancel: Option<GitCancellation>,
) -> Result<()> {
    let stashed = stash_local_changes_before_sync(repo_root, cancel.clone())?;

    // `git pull --ff-only` only consults the branch's upstream remote. After a
    // forge merge the merge commit may live on a different configured remote
    // (e.g. merged on GitLab while the branch tracks GitHub), so the current
    // branch is first fast-forwarded to each fetched remote-tracking ref.
    let current_branch = current_branch_with_cancel(repo_root, cancel.clone())?;
    for remote in fetched_remotes {
        fast_forward_to_remote_tracking_ref(repo_root, remote, &current_branch, cancel.clone())?;
    }

    match pull_ff_only(repo_root, cancel.clone()) {
        Ok(output) => {
            print_pull_output(output);
            if stashed {
                print_post_merge_stash_note();
            }
            Ok(())
        }
        Err(error) if is_local_changes_blocking_pull(&error) => {
            if !stashed {
                stash_local_changes_before_sync(repo_root, cancel.clone())?;
            }
            let output = pull_ff_only(repo_root, cancel)?;
            print_pull_output(output);
            print_post_merge_stash_note();
            Ok(())
        }
        Err(error) if is_stale_ref_lock_error(&error) => {
            eprintln!("Remote-tracking ref was stale; running git fetch before retry...");
            run_git_checked_with_cancel(repo_root, &["fetch"], cancel.clone())?;
            let output = pull_ff_only(repo_root, cancel)?;
            print_pull_output(output);
            if stashed {
                print_post_merge_stash_note();
            }
            Ok(())
        }
        Err(error) if upstream_already_satisfied(repo_root, &current_branch, cancel.clone()) => {
            // `git pull` always fetches the branch's upstream remote first,
            // so an unreachable upstream (e.g. an offline VM mirror) fails the
            // pull even when there is nothing to pull. When the upstream
            // tracking ref is already contained in HEAD the pull is a no-op
            // semantically, so the failure must not abort the flow.
            let details = format!("{error:#}")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            eprintln!(
                "\x1b[33mwarning: {details}; upstream tracking ref is already contained in the branch, continuing\x1b[0m"
            );
            if stashed {
                print_post_merge_stash_note();
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// True when the branch's upstream tracking ref is already an ancestor of
/// HEAD — meaning `git pull --ff-only` had nothing to do, so a failure caused
/// by an unreachable upstream remote is harmless.
fn upstream_already_satisfied(
    repo_root: &str,
    branch: &str,
    cancel: Option<GitCancellation>,
) -> bool {
    let Ok(Some(upstream_ref)) =
        crate::git::branch_upstream_ref_with_cancel(repo_root, branch, cancel.clone())
    else {
        return false;
    };
    run_git_with_cancel(
        repo_root,
        &["merge-base", "--is-ancestor", &upstream_ref, "HEAD"],
        cancel,
    )
    .map(|output| output.success)
    .unwrap_or(false)
}

/// Fast-forwards the current branch to `<remote>/<branch>` when that
/// remote-tracking ref exists. No-op when the remote does not carry the
/// branch; a genuine divergence surfaces as the `--ff-only` merge error.
fn fast_forward_to_remote_tracking_ref(
    repo_root: &str,
    remote: &str,
    branch: &str,
    cancel: Option<GitCancellation>,
) -> Result<()> {
    let tracking_ref = format!("{remote}/{branch}");
    let ref_exists = run_git_with_cancel(
        repo_root,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/remotes/{tracking_ref}"),
        ],
        cancel.clone(),
    )?;
    if !ref_exists.success {
        return Ok(());
    }
    let output =
        run_git_checked_with_cancel(repo_root, &["merge", "--ff-only", &tracking_ref], cancel)?;
    print_pull_output(output);
    Ok(())
}

fn pull_ff_only(repo_root: &str, cancel: Option<GitCancellation>) -> Result<String> {
    run_git_checked_with_cancel(repo_root, &["pull", "--ff-only"], cancel)
}

fn print_pull_output(output: String) {
    let output = output.trim();
    if !output.is_empty() {
        println!("{output}");
    }
}

fn worktree_is_clean(repo_root: &str, cancel: Option<GitCancellation>) -> Result<bool> {
    let status = run_git_checked_with_cancel(repo_root, &["status", "--porcelain"], cancel)?;
    Ok(status.trim().is_empty())
}

fn stash_local_changes_before_sync(
    repo_root: &str,
    cancel: Option<GitCancellation>,
) -> Result<bool> {
    if worktree_is_clean(repo_root, cancel.clone())? {
        return Ok(false);
    }

    run_git_checked_with_cancel(
        repo_root,
        &[
            "stash",
            "push",
            "-m",
            POST_MERGE_SYNC_STASH_MESSAGE,
            "--include-untracked",
        ],
        cancel,
    )?;
    Ok(true)
}

fn is_local_changes_blocking_pull(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("Your local changes to the following files would be overwritten")
        || message.contains("local changes would be overwritten by merge")
        || message.contains("would be overwritten by checkout")
}

fn is_stale_ref_lock_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("cannot lock ref") || message.contains("unable to update local ref")
}

fn print_post_merge_stash_note() {
    eprintln!(
        "Note: local changes that blocked post-merge sync were stashed ({POST_MERGE_SYNC_STASH_MESSAGE})."
    );
    eprintln!("Run `git stash list` and `git stash pop` only if you still need those changes.");
}

pub(crate) fn format_non_mergeable_pull_request_error(
    forge: ForgeKind,
    repo_root: &str,
    pr_number: u64,
    mergeable: &str,
    status: &str,
) -> String {
    let label = forge.pull_request_label();
    let mut message = format!(
        "{} #{} is not mergeable yet (mergeable: \x1b[31m{}\x1b[0m, status: \x1b[31m{}\x1b[0m)",
        capitalize_first(label),
        pr_number,
        mergeable,
        status
    );
    if let Some(conflicts_url) = forge.pull_conflicts_url(repo_root, pr_number) {
        message.push_str("\n\nTo see the issues in your browser, please visit:\n\n");
        message.push_str(&format!("\x1b[33m{}\x1b[0m", conflicts_url));
        message.push_str(&format!(
            "\n\nYou can also run `cg mg` / `cg merge` now, the conflict resolving will be done in your IDE of choice (e.g. VSCode), and the conflict tool should be opened automatically.\n If not, just select PR #{} from the list, and press V (or click the button) to open a disposable IDE merge workspace. Press R there afterwards to refresh the status.\n\n REMEMBER: Up to date IDE's have its conflict resolving tool based on creating a disposable worktree/workspace, steps are across IDE's usually the same, or very similar:\n\n 1. Select conflicting file marked with `!` in newly created worktree/workspace in Source Control tab.\n 2. Resolve problems directly in editor, or click the button to open the conflict resolving tool.\n 3. Accept 'Current Changes' or 'Incoming Changes' (or combine) as needed, and save the file(s).\n 4. It is usually enough to stage changed/resolved files. Commit is not needed.",
            pr_number
        ));
    }
    message
}

fn capitalize_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ForgeMergeability;

    #[test]
    fn mergeability_pending_detection_includes_gitlab_checking() {
        let checking = ForgeMergeability {
            mergeable: "checking".to_string(),
            merge_state_status: "checking".to_string(),
        };
        assert!(checking.is_pending());
        assert!(!checking.is_mergeable());
        assert!(!checking.is_definitively_not_mergeable());
    }

    #[test]
    fn mergeability_pending_detection_includes_unknown() {
        let unknown = ForgeMergeability {
            mergeable: "UNKNOWN".to_string(),
            merge_state_status: "UNKNOWN".to_string(),
        };
        assert!(unknown.is_pending());
        assert!(!unknown.is_definitively_not_mergeable());
    }

    #[test]
    fn mergeability_blocked_detection_does_not_retry_conflicts() {
        let blocked = ForgeMergeability {
            mergeable: "CONFLICTING".to_string(),
            merge_state_status: "cannot_be_merged".to_string(),
        };
        assert!(!blocked.is_pending());
        assert!(blocked.is_definitively_not_mergeable());
    }

    #[test]
    fn gitlab_conflict_status_is_not_pending() {
        let conflict = ForgeMergeability {
            mergeable: "conflict".to_string(),
            merge_state_status: "conflict".to_string(),
        };
        assert!(!conflict.is_mergeable());
        assert!(!conflict.is_pending());
        assert!(conflict.is_definitively_not_mergeable());
    }

    #[test]
    fn mergeability_retry_policy_uses_eleven_five_second_retries() {
        assert_eq!(MERGEABILITY_PENDING_RETRY_SECONDS, 5);
        assert_eq!(MERGEABILITY_PENDING_MAX_RETRIES, 11);
    }

    #[test]
    fn local_changes_blocking_pull_detection_matches_git_messages() {
        let error = anyhow::anyhow!(
            "git [\"pull\", \"--ff-only\"] failed in /repo: error: Your local changes to the following files would be overwritten by merge:\n\tapps/comfyhome-ui/Cargo.lock"
        );
        assert!(is_local_changes_blocking_pull(&error));

        let checkout_error = anyhow::anyhow!(
            "error: Your local changes to the following files would be overwritten by checkout:\n\tCargo.lock"
        );
        assert!(is_local_changes_blocking_pull(&checkout_error));
    }

    #[test]
    fn stale_ref_lock_error_detection_matches_git_messages() {
        let error = anyhow::anyhow!(
            "git [\"pull\", \"--ff-only\"] failed in /repo: error: cannot lock ref 'refs/remotes/gitLAB/branch': is at abc but expected def"
        );
        assert!(is_stale_ref_lock_error(&error));

        let error2 = anyhow::anyhow!(
            "git [\"pull\", \"--ff-only\"] failed in /repo: ! abc..def  branch -> gitLAB/branch  (unable to update local ref)"
        );
        assert!(is_stale_ref_lock_error(&error2));

        let non_stale = anyhow::anyhow!("some other error");
        assert!(!is_stale_ref_lock_error(&non_stale));
    }

    #[test]
    fn format_non_mergeable_pull_request_error_colors_status_values() {
        let message = format_non_mergeable_pull_request_error(
            ForgeKind::GitHub,
            "C:/repo",
            9,
            "CONFLICTING",
            "DIRTY",
        );

        assert!(message.contains("\x1b[31mCONFLICTING\x1b[0m"));
        assert!(message.contains("\x1b[31mDIRTY\x1b[0m"));
    }

    fn temp_dir(test_name: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "comfygit-merge-readiness-tests-{}-{}-{}",
            test_name,
            std::process::id(),
            unique
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn init_repo(path: &std::path::Path) {
        let path = path.display().to_string();
        run_git_checked_with_cancel(&path, &["init", "-b", "main"], None).expect("init repo");
        run_git_checked_with_cancel(&path, &["config", "user.name", "ComfyGit Tests"], None)
            .expect("configure user.name");
        run_git_checked_with_cancel(
            &path,
            &["config", "user.email", "tests@comfygit.invalid"],
            None,
        )
        .expect("configure user.email");
        run_git_checked_with_cancel(&path, &["commit", "--allow-empty", "-m", "init"], None)
            .expect("create initial commit");
    }

    fn head(repo_root: &str) -> String {
        run_git_checked_with_cancel(repo_root, &["rev-parse", "HEAD"], None)
            .expect("rev-parse HEAD")
            .trim()
            .to_string()
    }

    #[test]
    fn fast_forward_to_remote_tracking_ref_advances_to_remote_commit() {
        // Simulates the post-merge case: the merge commit landed on the
        // remote while local HEAD is still behind — exactly what
        // `git pull --ff-only` cannot fix when upstream is another remote.
        let remote_dir = temp_dir("ff-remote");
        init_repo(&remote_dir);
        let remote_root = remote_dir.display().to_string();

        let local_dir = temp_dir("ff-local");
        init_repo(&local_dir);
        let local_root = local_dir.display().to_string();
        run_git_checked_with_cancel(
            &local_root,
            &["remote", "add", "gitLAB", &remote_root],
            None,
        )
        .expect("add gitLAB remote");

        // Shared history: local resets to the remote's initial commit.
        run_git_checked_with_cancel(&local_root, &["fetch", "gitLAB"], None).expect("fetch");
        run_git_checked_with_cancel(&local_root, &["reset", "--hard", "gitLAB/main"], None)
            .expect("reset local to remote head");

        // Remote advances (the merge commit); local stays behind.
        run_git_checked_with_cancel(
            &remote_root,
            &["commit", "--allow-empty", "-m", "merge commit"],
            None,
        )
        .expect("create remote commit");
        run_git_checked_with_cancel(&local_root, &["fetch", "gitLAB"], None).expect("re-fetch");
        assert_ne!(head(&local_root), head(&remote_root));

        fast_forward_to_remote_tracking_ref(&local_root, "gitLAB", "main", None)
            .expect("fast-forward to remote-tracking ref");
        assert_eq!(head(&local_root), head(&remote_root));

        // Re-running is a no-op ("Already up to date").
        fast_forward_to_remote_tracking_ref(&local_root, "gitLAB", "main", None)
            .expect("idempotent fast-forward");

        // A remote that does not carry the branch is skipped quietly.
        fast_forward_to_remote_tracking_ref(&local_root, "gitLAB", "missing-branch", None)
            .expect("skip missing remote-tracking ref");

        std::fs::remove_dir_all(&remote_dir).ok();
        std::fs::remove_dir_all(&local_dir).ok();
    }
}
