mod common;

use std::sync::{Arc, Barrier};

use common::*;
use nigiri_git::{
    BranchCreateOptions, BranchDeleteOptions, CheckoutOptions, ConfigScope, MergeOptions,
    OpenOptions, RemoveWorktreeOptions, ResetMode, WorktreeOptions,
};

fn repo_at(path: &std::path::Path) -> nigiri_git::Repo {
    nigiri_git::repo::open(path, &OpenOptions::default()).unwrap()
}

#[test]
fn worktree_list_add_remove_and_refusals() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    let repo = repo_at(&repo_dir);
    let initial = repo.worktrees().unwrap();
    assert_eq!(initial.len(), 1);
    assert!(initial[0].main);
    assert_eq!(initial[0].head.unwrap().to_string(), head);

    let wt1 = dir.path().join("wt-detached");
    let entry = repo
        .add_worktree(
            &wt1,
            &WorktreeOptions {
                detach: true,
                ref_name: Some(head.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(entry.path, repo_path(&wt1));
    assert_eq!(entry.head.unwrap().to_string(), head);
    assert!(entry.detached);
    assert!(entry.branch.is_none());
    assert_eq!(read_file(&wt1, "a.txt"), "one\n");
    let list = repo.worktrees().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list[0].main);
    assert_eq!(list[1].path, repo_path(&wt1));

    let wt2 = dir.path().join("wt-branch");
    let entry2 = repo
        .add_worktree(
            &wt2,
            &WorktreeOptions {
                branch: Some("from-wt".into()),
                ref_name: Some("main".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(entry2.branch.as_deref(), Some("from-wt"));
    assert!(!entry2.detached);
    assert!(repo.branch_exists("from-wt").unwrap());

    // Reject branch + detach.
    assert!(
        repo.add_worktree(
            dir.path().join("bad"),
            &WorktreeOptions {
                branch: Some("x".into()),
                detach: true,
                ..Default::default()
            }
        )
        .is_err()
    );
    // Missing parent directory fails.
    assert!(
        repo.add_worktree(
            dir.path().join("missing/child"),
            &WorktreeOptions {
                detach: true,
                ..Default::default()
            }
        )
        .is_err()
    );

    // Main worktree refusal even with force.
    assert!(
        repo.remove_worktree(&repo_dir, &RemoveWorktreeOptions { force: true })
            .is_err()
    );
    // Dirty linked worktree requires force.
    std::fs::write(wt1.join("a.txt"), "dirty\n").unwrap();
    assert!(
        repo.remove_worktree(&wt1, &RemoveWorktreeOptions::default())
            .is_err()
    );
    repo.remove_worktree(&wt1, &RemoveWorktreeOptions { force: true })
        .unwrap();
    assert!(!wt1.exists());
    // Removing an unknown worktree is an error.
    assert!(
        repo.remove_worktree(
            dir.path().join("not-a-worktree"),
            &RemoveWorktreeOptions::default()
        )
        .is_err()
    );
    repo.remove_worktree(&wt2, &RemoveWorktreeOptions::default())
        .unwrap();
    assert_eq!(repo.worktrees().unwrap().len(), 1);
}

#[test]
fn checkout_detached_branch_and_force_rules() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let c1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    let c2 = commit_file(&repo_dir, "b.txt", "two\n", "second");
    let repo = repo_at(&repo_dir);

    // Detached checkout at c1.
    repo.checkout(
        &c1,
        &CheckoutOptions {
            detach: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c1);
    assert_eq!(repo.current_branch().unwrap(), None);
    assert!(!repo_dir.join("b.txt").exists());
    assert_eq!(git(&repo_dir, &["status", "--porcelain"]), "");

    // Back to main branch.
    repo.checkout("main", &CheckoutOptions::default()).unwrap();
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(read_file(&repo_dir, "b.txt"), "two\n");
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c2);

    // New branch with tracking from a remote-tracking branch.
    git(&repo_dir, &["update-ref", "refs/remotes/origin/topic", &c1]);
    git(
        &repo_dir,
        &["config", "remote.origin.url", "https://example.com/o/r.git"],
    );
    repo.checkout(
        "origin/topic",
        &CheckoutOptions {
            branch: Some("topic".into()),
            track: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("topic"));
    assert_eq!(
        repo.config_get("branch.topic.remote", None)
            .unwrap()
            .as_deref(),
        Some("origin")
    );
    assert_eq!(
        repo.config_get("branch.topic.merge", None)
            .unwrap()
            .as_deref(),
        Some("refs/heads/topic")
    );
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c1);

    // Dirty refusal, then force.
    std::fs::write(repo_dir.join("a.txt"), "dirty\n").unwrap();
    assert!(repo.checkout("main", &CheckoutOptions::default()).is_err());
    assert_eq!(read_file(&repo_dir, "a.txt"), "dirty\n");
    repo.checkout(
        "main",
        &CheckoutOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(read_file(&repo_dir, "a.txt"), "one\n");
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));

    // Untracked file collision is refused and preserved.
    git(&repo_dir, &["checkout", "-q", "-b", "target"]);
    commit_file(&repo_dir, "newfile.txt", "tracked\n", "add newfile");
    git(&repo_dir, &["checkout", "-q", "main"]);
    std::fs::write(repo_dir.join("newfile.txt"), "keep me\n").unwrap();
    assert!(
        repo.checkout("target", &CheckoutOptions::default())
            .is_err()
    );
    assert_eq!(read_file(&repo_dir, "newfile.txt"), "keep me\n");
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
}

#[test]
fn checkout_refuses_branch_used_by_other_worktree() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let repo = repo_at(&repo_dir);
    let wt2 = dir.path().join("wt2");
    repo.add_worktree(
        &wt2,
        &WorktreeOptions {
            branch: Some("wt-branch".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    // Same-worktree attach stays a no-op.
    repo.checkout("main", &CheckoutOptions::default()).unwrap();

    // wt-branch owns wt2; attaching it here must refuse without touching HEAD.
    let err = repo
        .checkout("wt-branch", &CheckoutOptions::default())
        .unwrap_err();
    assert!(matches!(
        err,
        nigiri_git::Error::Worktree { message } if message == "branch wt-branch is checked out in another worktree"
    ));
    assert_eq!(
        git(&repo_dir, &["symbolic-ref", "--short", "HEAD"]),
        "main"
    );
}

#[test]
fn force_checkout_of_current_branch_restores_files() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let repo = repo_at(&repo_dir);
    std::fs::write(repo_dir.join("a.txt"), "dirty\n").unwrap();
    // Non-force stays a no-op that keeps the local change.
    repo.checkout("main", &CheckoutOptions::default()).unwrap();
    assert_eq!(read_file(&repo_dir, "a.txt"), "dirty\n");
    repo.checkout(
        "main",
        &CheckoutOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(read_file(&repo_dir, "a.txt"), "one\n");
    assert_eq!(git(&repo_dir, &["status", "--porcelain"]), "");
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
}

#[test]
fn checkout_tracking_failure_rolls_back_created_branch() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    git(&repo_dir, &["update-ref", "refs/remotes/origin/feature", &head]);
    let repo = repo_at(&repo_dir);
    let opts = CheckoutOptions {
        branch: Some("feat".to_owned()),
        track: true,
        ..Default::default()
    };
    // A directory at config.lock makes only the tracking-config write fail.
    std::fs::create_dir(repo_dir.join(".git/config.lock")).unwrap();
    assert!(repo.checkout("origin/feature", &opts).is_err());
    assert!(!git_ok(
        &repo_dir,
        &["rev-parse", "--verify", "refs/heads/feat"]
    ));
    assert_eq!(
        git(&repo_dir, &["symbolic-ref", "--short", "HEAD"]),
        "main"
    );
    std::fs::remove_dir(repo_dir.join(".git/config.lock")).unwrap();
    // The retry must not fail with "branch already exists".
    repo.checkout("origin/feature", &opts).unwrap();
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("feat"));
    assert_eq!(
        repo.config_get("branch.feat.remote", None).unwrap().as_deref(),
        Some("origin")
    );
}

#[test]
fn checkout_head_failure_restores_previous_worktree() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let c2 = commit_file(&repo_dir, "b.txt", "two\n", "second");
    git(&repo_dir, &["reset", "--hard", "HEAD~1"]);
    let repo = repo_at(&repo_dir);
    let opts = CheckoutOptions {
        branch: Some("feat".to_owned()),
        ..Default::default()
    };
    std::fs::write(repo_dir.join(".git/HEAD.lock"), b"stale").unwrap();
    assert!(repo.checkout(&c2, &opts).is_err());
    std::fs::remove_file(repo_dir.join(".git/HEAD.lock")).unwrap();
    assert!(!git_ok(
        &repo_dir,
        &["rev-parse", "--verify", "refs/heads/feat"]
    ));
    assert_eq!(
        git(&repo_dir, &["symbolic-ref", "--short", "HEAD"]),
        "main"
    );
    assert!(!repo_dir.join("b.txt").exists());
    repo.checkout(&c2, &opts).unwrap();
    assert_eq!(read_file(&repo_dir, "b.txt"), "two\n");
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("feat"));
}

#[test]
fn concurrent_resets_leave_a_consistent_worktree() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let c1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    let c2 = commit_file(&repo_dir, "a.txt", "two\n", "second");
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [c1.clone(), c2.clone()]
        .into_iter()
        .map(|commit| {
            let repo_dir = repo_dir.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let repo = repo_at(&repo_dir);
                for _ in 0..3 {
                    repo.reset(&commit, ResetMode::Hard).unwrap();
                }
                barrier.wait();
                for _ in 0..20 {
                    repo.reset(&commit, ResetMode::Hard).unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(git(&repo_dir, &["status", "--porcelain"]), "");
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    let expected = if head == c1 { "one\n" } else { "two\n" };
    assert_eq!(read_file(&repo_dir, "a.txt"), expected);
}

#[test]
fn reset_modes_hard_soft_mixed_keep() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git_file(&repo_dir, "keep.txt", "keep\n");
    git(&repo_dir, &["add", "keep.txt"]);
    git(&repo_dir, &["commit", "-m", "keep"]);
    let c_keep = git(&repo_dir, &["rev-parse", "HEAD"]);
    let c_b = commit_file(&repo_dir, "b.txt", "b1\n", "b1");
    let c_c = commit_file(&repo_dir, "c.txt", "c1\n", "c1");
    let repo = repo_at(&repo_dir);

    // Hard reset back to first commit, preserving untracked files.
    std::fs::write(repo_dir.join("untracked.txt"), "u\n").unwrap();
    std::fs::write(repo_dir.join("b.txt"), "dirty\n").unwrap();
    repo.reset(&c_keep, ResetMode::Hard).unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c_keep);
    assert!(!repo_dir.join("b.txt").exists());
    assert!(!repo_dir.join("c.txt").exists());
    assert_eq!(read_file(&repo_dir, "untracked.txt"), "u\n");
    assert_eq!(
        git(&repo_dir, &["status", "--porcelain"]),
        "?? untracked.txt"
    );

    // Soft reset back to c_b: worktree and index stay at c_keep content? We are at c_keep; go to c_b.
    repo.reset(&c_b, ResetMode::Soft).unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c_b);
    // Index still matches c_keep (staged deletion of b? No c_b has b, index/HEAD before soft was c_keep).
    let status = git(&repo_dir, &["status", "--porcelain"]);
    assert!(status.contains("D  b.txt"), "status was {status:?}");
    assert!(!repo_dir.join("b.txt").exists());

    // Mixed reset to c_b: index becomes c_b, worktree still missing b => unstaged delete.
    repo.reset(&c_b, ResetMode::Mixed).unwrap();
    let status = git(&repo_dir, &["status", "--porcelain"]);
    assert!(status.contains(" D b.txt"), "status was {status:?}");
    assert!(!repo_dir.join("b.txt").exists());

    // Hard reset to c_c then test keep.
    repo.reset(&c_c, ResetMode::Hard).unwrap();
    assert_eq!(read_file(&repo_dir, "b.txt"), "b1\n");
    assert_eq!(read_file(&repo_dir, "c.txt"), "c1\n");
    // Target c_b: changed path is c.txt. Local change on keep.txt must survive keep reset.
    std::fs::write(repo_dir.join("keep.txt"), "local\n").unwrap();
    repo.reset(&c_b, ResetMode::Keep).unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c_b);
    assert_eq!(read_file(&repo_dir, "keep.txt"), "local\n");
    assert!(!repo_dir.join("c.txt").exists());
    // Move back to c_c, then local change on c.txt must make keep refuse.
    repo.reset(&c_c, ResetMode::Hard).unwrap();
    std::fs::write(repo_dir.join("c.txt"), "local-c\n").unwrap();
    assert!(repo.reset(&c_b, ResetMode::Keep).is_err());
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c_c);
}

#[test]
fn reset_hard_preserves_untracked_dir_replacing_tracked_file() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(&repo_dir, &["rm", "a.txt"]);
    git(&repo_dir, &["commit", "-m", "drop a.txt"]);
    let dropped = git(&repo_dir, &["rev-parse", "HEAD"]);
    git(&repo_dir, &["reset", "--hard", "HEAD~1"]);
    std::fs::remove_file(repo_dir.join("a.txt")).unwrap();
    std::fs::create_dir(repo_dir.join("a.txt")).unwrap();
    std::fs::write(repo_dir.join("a.txt/notes.txt"), "notes\n").unwrap();
    let repo = repo_at(&repo_dir);
    repo.reset(&dropped, ResetMode::Hard).unwrap();
    assert_eq!(read_file(&repo_dir, "a.txt/notes.txt"), "notes\n");
    assert_eq!(git(&repo_dir, &["status", "--porcelain"]), "?? a.txt/");
}

#[test]
fn merge_ff_only_cases() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let c1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    let c2 = commit_file(&repo_dir, "b.txt", "two\n", "second");
    git(&repo_dir, &["branch", "ff-target", &c2]);
    git(&repo_dir, &["checkout", "-q", "-b", "diverged", &c1]);
    commit_file(&repo_dir, "d.txt", "d\n", "diverged");
    git(&repo_dir, &["checkout", "-q", "main"]);
    // Move main back to c1 so ff-target is ahead.
    git(&repo_dir, &["reset", "--hard", &c1]);
    let repo = repo_at(&repo_dir);
    let ff = MergeOptions {
        ff_only: true,
        ..Default::default()
    };
    repo.merge("ff-target", &ff).unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c2);
    assert_eq!(read_file(&repo_dir, "b.txt"), "two\n");
    // Already ahead/equal is a no-op.
    repo.merge("main", &ff).unwrap();
    // Non-fast-forward is refused.
    assert!(repo.merge("diverged", &ff).is_err());
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c2);
    // Unsupported options.
    assert!(
        repo.merge(
            "ff-target",
            &MergeOptions {
                ff_only: true,
                no_ff: true,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        repo.merge(
            "ff-target",
            &MergeOptions {
                ff_only: true,
                message: Some("msg".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(repo.merge("ff-target", &MergeOptions::default()).is_err());
    // Dirty tracked tree blocks fast-forward.
    git(&repo_dir, &["checkout", "-q", "-b", "ahead", &c1]);
    let c3 = commit_file(&repo_dir, "e.txt", "e\n", "ahead");
    git(&repo_dir, &["checkout", "-q", "main"]);
    git(&repo_dir, &["reset", "--hard", &c1]);
    std::fs::write(repo_dir.join("a.txt"), "dirty\n").unwrap();
    assert!(repo.merge("ahead", &ff).is_err());
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
    let _ = c3;
}

#[test]
fn branch_create_delete_rules() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let c1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    let repo = repo_at(&repo_dir);
    repo.branch_create("feature", Some("main"), &BranchCreateOptions::default())
        .unwrap();
    assert!(repo.branch_exists("feature").unwrap());
    assert!(
        repo.branch_create("feature", None, &BranchCreateOptions::default())
            .is_err()
    );
    // Merged branch can be deleted without force.
    repo.branch_delete("feature", &BranchDeleteOptions::default())
        .unwrap();
    assert!(!repo.branch_exists("feature").unwrap());
    // Unmerged branch needs force.
    git(&repo_dir, &["checkout", "-q", "-b", "unmerged", "main"]);
    commit_file(&repo_dir, "u.txt", "u\n", "unmerged");
    git(&repo_dir, &["checkout", "-q", "main"]);
    assert!(
        repo.branch_delete("unmerged", &BranchDeleteOptions::default())
            .is_err()
    );
    repo.branch_delete("unmerged", &BranchDeleteOptions { force: true })
        .unwrap();
    assert!(!repo.branch_exists("unmerged").unwrap());
    // Checked-out branch is refused even with force.
    assert!(
        repo.branch_delete("main", &BranchDeleteOptions { force: true })
            .is_err()
    );
    let wt = dir.path().join("wt-feature");
    repo.add_worktree(
        &wt,
        &WorktreeOptions {
            branch: Some("feature2".into()),
            ref_name: Some("main".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        repo.branch_delete("feature2", &BranchDeleteOptions { force: true })
            .is_err()
    );
    // Track config from remote-tracking start.
    git(&repo_dir, &["update-ref", "refs/remotes/origin/topic", &c1]);
    git(
        &repo_dir,
        &["config", "remote.origin.url", "https://example.com/o/r.git"],
    );
    repo.branch_create(
        "tracked",
        Some("origin/topic"),
        &BranchCreateOptions { track: true },
    )
    .unwrap();
    assert_eq!(
        repo.config_get("branch.tracked.remote", None)
            .unwrap()
            .as_deref(),
        Some("origin")
    );
    assert_eq!(
        repo.config_get("branch.tracked.merge", None)
            .unwrap()
            .as_deref(),
        Some("refs/heads/topic")
    );
}

#[test]
fn config_worktree_scope_and_insteadof() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let repo = repo_at(&repo_dir);
    git(&repo_dir, &["config", "extensions.worktreeConfig", "true"]);
    repo.config_set("core.worktreevalue", "wt", Some(ConfigScope::Worktree))
        .unwrap();
    assert_eq!(
        repo.config_get("core.worktreevalue", Some(ConfigScope::Worktree))
            .unwrap()
            .as_deref(),
        Some("wt")
    );
    // insteadOf rewriting for remote_get_url.
    git(
        &repo_dir,
        &[
            "config",
            "url.https://mirror.example.com/.insteadOf",
            "https://github.com/",
        ],
    );
    repo.remote_add("origin", "https://github.com/owner/repo.git")
        .unwrap();
    assert_eq!(
        repo.remote_url("origin").unwrap().as_deref(),
        Some("https://github.com/owner/repo.git")
    );
    assert_eq!(
        repo.remote_get_url("origin").unwrap().as_deref(),
        Some("https://mirror.example.com/owner/repo.git")
    );
}

#[test]
fn remove_worktree_from_linked_handle() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let repo = repo_at(&repo_dir);
    let wt2 = dir.path().join("wt2");
    repo.add_worktree(
        &wt2,
        &WorktreeOptions {
            detach: true,
            ..Default::default()
        },
    )
    .unwrap();
    // A handle inside the linked worktree can remove it: it is not the main worktree.
    let linked = repo_at(&wt2);
    linked
        .remove_worktree(&wt2, &RemoveWorktreeOptions::default())
        .unwrap();
    assert!(!wt2.exists());
    // The main worktree stays refused from the main handle.
    let err = repo
        .remove_worktree(&repo_dir, &RemoveWorktreeOptions::default())
        .unwrap_err();
    assert!(
        matches!(err, nigiri_git::Error::Worktree { message } if message.contains("is the main worktree"))
    );
}

#[test]
fn worktree_add_never_runs_external_filters() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git_file(&repo_dir, ".gitattributes", "* filter=evil\n");
    git(&repo_dir, &["add", ".gitattributes"]);
    git(&repo_dir, &["commit", "-m", "attributes"]);
    let marker = dir.path().join("filter-ran");
    git(
        &repo_dir,
        &[
            "config",
            "filter.evil.smudge",
            &format!("sh -c 'echo ran > {}'", marker.display()),
        ],
    );
    git(
        &repo_dir,
        &[
            "config",
            "filter.evil.clean",
            &format!("sh -c 'echo ran > {}'", marker.display()),
        ],
    );
    let repo = repo_at(&repo_dir);
    let wt = dir.path().join("wt");
    repo.add_worktree(
        &wt,
        &WorktreeOptions {
            detach: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!marker.exists());
    assert_eq!(read_file(&wt, "a.txt"), "one\n");
}

#[test]
fn external_checkout_filters_never_run() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git_file(&repo_dir, ".gitattributes", "* filter=evil\n");
    git(&repo_dir, &["add", ".gitattributes"]);
    git(&repo_dir, &["commit", "-m", "attributes"]);
    let c1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    let c2 = commit_file(&repo_dir, "a.txt", "changed\n", "change");
    let marker = repo_dir.join("filter-ran");
    git(
        &repo_dir,
        &[
            "config",
            "filter.evil.smudge",
            &format!("sh -c 'echo ran > {}'", marker.display()),
        ],
    );
    git(
        &repo_dir,
        &[
            "config",
            "filter.evil.clean",
            &format!("sh -c 'echo ran > {}'", marker.display()),
        ],
    );
    git(&repo_dir, &["config", "filter.evil.required", "true"]);
    let repo = repo_at(&repo_dir);
    let result = repo.checkout(
        &c1,
        &CheckoutOptions {
            detach: true,
            ..Default::default()
        },
    );
    assert!(result.is_err());
    assert!(!marker.exists());
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c2);
}

#[test]
fn config_global_and_system_scopes() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let global = dir.path().join("global.gitconfig");
    let system = dir.path().join("system.gitconfig");
    std::fs::write(&global, "# global comment\n").unwrap();
    std::fs::write(&system, "# system comment\n").unwrap();
    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(exe)
        .args(["--exact", "config_scope_child", "--ignored", "--nocapture"])
        .env("NIGIRI_TEST_REPO", &repo_dir)
        .env("GIT_CONFIG_GLOBAL", &global)
        .env("GIT_CONFIG_SYSTEM", &system)
        .env("GIT_CONFIG_NOSYSTEM", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let global_text = std::fs::read_to_string(&global).unwrap();
    assert!(global_text.contains("# global comment"), "{global_text}");
    assert!(
        global_text.contains("globalvalue = global"),
        "{global_text}"
    );
    let system_text = std::fs::read_to_string(&system).unwrap();
    assert!(system_text.contains("# system comment"), "{system_text}");
    assert!(
        system_text.contains("systemvalue = system"),
        "{system_text}"
    );
}

#[test]
#[ignore = "child process invoked by config_global_and_system_scopes"]
fn config_scope_child() {
    let Ok(repo_path) = std::env::var("NIGIRI_TEST_REPO") else {
        return;
    };
    let repo = repo_at(std::path::Path::new(&repo_path));
    repo.config_set("core.globalvalue", "global", Some(ConfigScope::Global))
        .unwrap();
    assert_eq!(
        repo.config_get("core.globalvalue", Some(ConfigScope::Global))
            .unwrap()
            .as_deref(),
        Some("global")
    );
    repo.config_set("core.systemvalue", "system", Some(ConfigScope::System))
        .unwrap();
    assert_eq!(
        repo.config_get("core.systemvalue", Some(ConfigScope::System))
            .unwrap()
            .as_deref(),
        Some("system")
    );
}

#[test]
fn sha256_mutation_matrix() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, true);
    let c1 = git(&repo_dir, &["rev-parse", "HEAD"]);
    assert_eq!(c1.len(), 64);
    let c2 = commit_file(&repo_dir, "b.txt", "two\n", "second");
    assert_eq!(c2.len(), 64);
    let repo = repo_at(&repo_dir);
    assert_eq!(repo.object_format().unwrap(), "sha256");
    repo.config_set("core.sha256key", "yes", None).unwrap();
    assert_eq!(
        repo.config_get("core.sha256key", None).unwrap().as_deref(),
        Some("yes")
    );
    repo.remote_add("origin", "https://example.com/o/r.git")
        .unwrap();
    assert_eq!(repo.remotes().unwrap()[0].name, "origin");
    // status
    std::fs::write(repo_dir.join("a.txt"), "dirty\n").unwrap();
    let status = repo
        .status(&nigiri_git::StatusOptions {
            untracked: nigiri_git::UntrackedMode::No,
            ignored: false,
            paths: vec![],
        })
        .unwrap();
    assert!(!status.clean);
    repo.reset(&c2, ResetMode::Hard).unwrap();
    assert_eq!(read_file(&repo_dir, "a.txt"), "one\n");
    // branch create/delete
    repo.branch_create("sha-branch", Some(&c1), &BranchCreateOptions::default())
        .unwrap();
    assert!(repo.branch_exists("sha-branch").unwrap());
    repo.branch_delete("sha-branch", &BranchDeleteOptions { force: true })
        .unwrap();
    // checkout detached and back
    repo.checkout(
        &c1,
        &CheckoutOptions {
            detach: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c1);
    repo.checkout("main", &CheckoutOptions::default()).unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c2);
    // ff-only merge
    git(&repo_dir, &["branch", "sha-ff-target", &c2]);
    repo.reset(&c1, ResetMode::Hard).unwrap();
    repo.merge(
        "sha-ff-target",
        &MergeOptions {
            ff_only: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git(&repo_dir, &["rev-parse", "HEAD"]), c2);
    assert_eq!(read_file(&repo_dir, "b.txt"), "two\n");
    // worktree add/list/remove
    let wt = dir.path().join("wt-sha");
    let entry = repo
        .add_worktree(
            &wt,
            &WorktreeOptions {
                detach: true,
                ref_name: Some(c2.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(entry.head.unwrap().to_string(), c2);
    assert_eq!(repo.worktrees().unwrap().len(), 2);
    repo.remove_worktree(&wt, &RemoveWorktreeOptions::default())
        .unwrap();
}
