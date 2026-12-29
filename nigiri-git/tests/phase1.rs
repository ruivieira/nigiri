mod common;

use std::sync::Arc;

use common::*;
use nigiri_git::{
    CloneOptions, ConfigScope, DiscoverOptions, FetchOptions, InitOptions, LsRemoteOptions,
    ObjectFormat, OpenOptions, StatusOptions, UntrackedMode,
};

fn policy() -> Arc<dyn nigiri_git::AccessPolicy> {
    Arc::new(TestPolicy::default())
}

#[test]
fn open_discover_and_identity() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    let root = repo.root().unwrap();
    assert_eq!(root, repo_path(&repo_dir));
    assert!(repo.git_dir().unwrap().ends_with(".git"));
    let head = repo.head().unwrap();
    assert_eq!(head.to_string(), git(&repo_dir, &["rev-parse", "HEAD"]));
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(repo.object_format().unwrap(), "sha1");
    let nested = repo_dir.join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    let discovered = nigiri_git::discover(&nested, &DiscoverOptions::default()).unwrap();
    assert_eq!(discovered.root().unwrap(), repo_path(&repo_dir));
    let ceiling = nigiri_git::discover(
        &nested,
        &DiscoverOptions {
            ceiling_dirs: vec![repo_dir.clone()],
            cross_fs: false,
        },
    );
    // Ceiling directory itself is ignored as a repository location; discovery must fail.
    assert!(ceiling.is_err());
    let below_ceiling = nigiri_git::discover(
        &nested,
        &DiscoverOptions {
            ceiling_dirs: vec![dir.path().to_path_buf()],
            cross_fs: false,
        },
    )
    .unwrap();
    assert_eq!(below_ceiling.root().unwrap(), repo_path(&repo_dir));
}

#[test]
fn init_branch_bare_and_sha256() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("new");
    let repo = nigiri_git::init(
        &repo_dir,
        &InitOptions {
            bare: false,
            initial_branch: Some("trunk".into()),
            object_format: Some(ObjectFormat::Sha256),
        },
    )
    .unwrap();
    assert_eq!(repo.object_format().unwrap(), "sha256");
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("trunk"));
    assert!(repo.head().is_err());
    let bare_dir = dir.path().join("bare.git");
    let bare = nigiri_git::init(
        &bare_dir,
        &InitOptions {
            bare: true,
            initial_branch: Some("main".into()),
            object_format: Some(ObjectFormat::Sha1),
        },
    )
    .unwrap();
    assert!(bare.root().is_err());
    assert_eq!(bare.object_format().unwrap(), "sha1");
    // Reject a non-directory path.
    let file = dir.path().join("file");
    std::fs::write(&file, "x").unwrap();
    assert!(nigiri_git::init(&file, &InitOptions::default()).is_err());
}

#[test]
fn rev_parse_refs_ancestry_and_sha256_oids() {
    for sha256 in [false, true] {
        let dir = tmpdir();
        let repo_dir = dir.path().join("repo");
        init_repo(&repo_dir, sha256);
        let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
        let first = git(&repo_dir, &["rev-parse", "HEAD"]);
        let expected_len = if sha256 { 64 } else { 40 };
        assert_eq!(first.len(), expected_len);
        assert_eq!(repo.rev_parse("HEAD", &Default::default()).unwrap(), first);
        assert_eq!(
            repo.rev_parse(
                "HEAD",
                &nigiri_git::RevParseOptions {
                    short: Some(7),
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
            7
        );
        let second = commit_file(&repo_dir, "b.txt", "two\n", "second");
        assert_eq!(repo.head().unwrap().to_string(), second);
        assert_eq!(repo.ref_oid("refs/heads/main").unwrap(), second);
        assert!(repo.ref_exists("refs/heads/main").unwrap());
        assert!(!repo.ref_exists("refs/heads/nope").unwrap());
        assert!(repo.branch_exists("main").unwrap());
        assert!(!repo.branch_exists("nope").unwrap());
        assert_eq!(repo.branches(false).unwrap(), vec!["main".to_string()]);
        assert_eq!(repo.merge_base("HEAD", "HEAD").unwrap(), second);
        assert!(repo.is_ancestor(&first, &second).unwrap());
        assert!(!repo.is_ancestor(&second, &first).unwrap());
        let ab = repo.ahead_behind("HEAD", &first).unwrap();
        assert_eq!(ab.ahead, 1);
        assert_eq!(ab.behind, 0);
        // Option-like revisions are rejected.
        assert!(repo.rev_parse("--all", &Default::default()).is_err());
        // Wrong-format OID is rejected.
        let wrong = if sha256 {
            "a".repeat(40)
        } else {
            "a".repeat(64)
        };
        assert!(repo.rev_parse(&wrong, &Default::default()).is_err());
    }
}

#[test]
fn ref_oid_keeps_annotated_tag_target() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(&repo_dir, &["tag", "-a", "v1", "-m", "release"]);
    let tag_oid = git(&repo_dir, &["rev-parse", "refs/tags/v1"]);
    let commit_oid = git(&repo_dir, &["rev-parse", "refs/tags/v1^{}"]);
    assert_ne!(tag_oid, commit_oid);
    git(&repo_dir, &["symbolic-ref", "refs/tags/sym", "refs/tags/v1"]);
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    assert_eq!(repo.ref_oid("refs/tags/v1").unwrap(), tag_oid);
    assert_eq!(repo.ref_oid("refs/tags/sym").unwrap(), tag_oid);
    assert_eq!(repo.ref_oid("HEAD").unwrap(), commit_oid);
    assert_eq!(repo.ref_oid("refs/heads/main").unwrap(), commit_oid);
}

#[test]
fn status_reports_type_change_with_t_code() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    std::fs::remove_file(repo_dir.join("a.txt")).unwrap();
    std::os::unix::fs::symlink("target", repo_dir.join("a.txt")).unwrap();
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    let status = repo
        .status(&StatusOptions {
            untracked: UntrackedMode::All,
            ignored: false,
            paths: vec![],
        })
        .unwrap();
    let entry = status.entries.iter().find(|e| e.path == "a.txt").unwrap();
    assert_eq!((entry.index, entry.worktree), (None, Some('T')));
    let porcelain = git(&repo_dir, &["status", "--porcelain"]);
    assert!(porcelain.lines().any(|l| l.starts_with(" T a.txt")));
}

#[test]
fn status_matches_porcelain() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git_file(&repo_dir, ".gitignore", "ignored.txt\n");
    git(&repo_dir, &["add", ".gitignore"]);
    git(&repo_dir, &["commit", "-m", "ignore"]);
    std::fs::write(repo_dir.join("a.txt"), "changed\n").unwrap();
    std::fs::write(repo_dir.join("staged.txt"), "staged\n").unwrap();
    git(&repo_dir, &["add", "staged.txt"]);
    std::fs::write(repo_dir.join("untracked.txt"), "u\n").unwrap();
    std::fs::write(repo_dir.join("ignored.txt"), "i\n").unwrap();
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    let status = repo
        .status(&StatusOptions {
            untracked: UntrackedMode::All,
            ignored: false,
            paths: vec![],
        })
        .unwrap();
    let paths: Vec<_> = status.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"a.txt"));
    assert!(paths.contains(&"staged.txt"));
    assert!(paths.contains(&"untracked.txt"));
    assert!(!paths.contains(&"ignored.txt"));
    let a = status.entries.iter().find(|e| e.path == "a.txt").unwrap();
    assert_eq!((a.index, a.worktree), (None, Some('M')));
    let s = status
        .entries
        .iter()
        .find(|e| e.path == "staged.txt")
        .unwrap();
    assert_eq!((s.index, s.worktree), (Some('A'), None));
    let u = status
        .entries
        .iter()
        .find(|e| e.path == "untracked.txt")
        .unwrap();
    assert_eq!((u.index, u.worktree), (None, Some('?')));
    assert!(!status.clean);
    let untracked_no = repo
        .is_clean(&StatusOptions {
            untracked: UntrackedMode::No,
            ignored: false,
            paths: vec![],
        })
        .unwrap();
    assert!(!untracked_no);
    let ignored = repo
        .status(&StatusOptions {
            untracked: UntrackedMode::All,
            ignored: true,
            paths: vec![],
        })
        .unwrap();
    assert!(
        ignored
            .entries
            .iter()
            .any(|e| e.path == "ignored.txt" && e.worktree == Some('!'))
    );
    let filtered = repo
        .status(&StatusOptions {
            untracked: UntrackedMode::All,
            ignored: false,
            paths: vec!["a.txt".into()],
        })
        .unwrap();
    assert_eq!(filtered.entries.len(), 1);
}

#[test]
fn status_rejects_filters_from_global_attribute_sources() {
    use nigiri_git::status::UNSUPPORTED_FILTER_DRIVERS;

    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let attrs = dir.path().join("custom-attributes");
    std::fs::write(&attrs, "*.txt filter=custom\n").unwrap();
    git(
        &repo_dir,
        &["config", "core.attributesFile", &attrs.to_string_lossy()],
    );
    git(&repo_dir, &["config", "filter.custom.clean", "cat"]);
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    let err = repo
        .status(&StatusOptions {
            untracked: UntrackedMode::Normal,
            ignored: false,
            paths: vec![],
        })
        .unwrap_err();
    assert!(
        matches!(err, nigiri_git::Error::Unsupported { message }
            if message == UNSUPPORTED_FILTER_DRIVERS)
    );
}

#[test]
fn config_and_remotes_local() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    assert!(repo.config_set("core.testkey", "value", None).is_ok());
    assert_eq!(
        repo.config_get("core.testkey", None).unwrap().as_deref(),
        Some("value")
    );
    assert_eq!(
        repo.config_get("core.testkey", Some(ConfigScope::Local))
            .unwrap()
            .as_deref(),
        Some("value")
    );
    assert_eq!(repo.config_get("core.missing", None).unwrap(), None);
    repo.remote_add("origin", "https://example.com/owner/repo.git")
        .unwrap();
    assert_eq!(repo.remotes().unwrap()[0].name, "origin");
    assert_eq!(
        repo.remote_url("origin").unwrap().as_deref(),
        Some("https://example.com/owner/repo.git")
    );
    assert_eq!(
        repo.remote_get_url("origin").unwrap().as_deref(),
        Some("https://example.com/owner/repo.git")
    );
    repo.remote_set_url("origin", "https://example.com/other/repo.git")
        .unwrap();
    assert_eq!(
        repo.remote_url("origin").unwrap().as_deref(),
        Some("https://example.com/other/repo.git")
    );
    repo.remote_remove("origin").unwrap();
    assert!(repo.remotes().unwrap().is_empty());
    // Comments preserved on local write.
    let config_path = repo_dir.join(".git/config");
    let original = std::fs::read_to_string(&config_path).unwrap();
    let with_comment = format!("# keep me\n{original}");
    std::fs::write(&config_path, with_comment).unwrap();
    repo.config_set("core.another", "x", Some(ConfigScope::Local))
        .unwrap();
    let after = std::fs::read_to_string(&config_path).unwrap();
    assert!(after.contains("# keep me"));
}

#[test]
fn remotes_reports_first_url_matching_remote_url() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(
        &repo_dir,
        &["remote", "add", "origin", "https://example.com/first/repo.git"],
    );
    git(
        &repo_dir,
        &[
            "config",
            "--add",
            "remote.origin.url",
            "https://example.com/second/repo.git",
        ],
    );
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    assert_eq!(
        repo.remotes().unwrap()[0].url,
        "https://example.com/first/repo.git"
    );
    assert_eq!(
        repo.remote_url("origin").unwrap().as_deref(),
        Some("https://example.com/first/repo.git")
    );
}

#[test]
fn remote_set_url_replaces_first_url_across_sections() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(
        &repo_dir,
        &["remote", "add", "origin", "https://example.com/first/repo.git"],
    );
    let config_path = repo_dir.join(".git/config");
    let second_section = "\n[remote \"origin\"]\n\turl = https://example.com/second/repo.git\n";
    std::fs::write(
        &config_path,
        std::fs::read_to_string(&config_path).unwrap() + second_section,
    )
    .unwrap();
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    repo.remote_set_url("origin", "https://example.com/third/repo.git")
        .unwrap();
    assert_eq!(
        repo.remote_url("origin").unwrap().as_deref(),
        Some("https://example.com/third/repo.git")
    );
    let all_urls = git(&repo_dir, &["config", "--get-all", "remote.origin.url"]);
    assert_eq!(all_urls.lines().count(), 2);
    assert!(all_urls.contains("https://example.com/second/repo.git"));
}

#[test]
fn remote_remove_preserves_unrelated_branch_settings() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(
        &repo_dir,
        &["remote", "add", "origin", "https://example.com/repo.git"],
    );
    git(&repo_dir, &["config", "branch.main.remote", "origin"]);
    git(&repo_dir, &["config", "branch.main.merge", "refs/heads/main"]);
    git(&repo_dir, &["config", "branch.main.rebase", "true"]);
    git(&repo_dir, &["config", "branch.main.description", "main line"]);
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    repo.remote_remove("origin").unwrap();
    assert!(repo.remotes().unwrap().is_empty());
    assert_eq!(
        git(&repo_dir, &["config", "--get", "branch.main.rebase"]),
        "true"
    );
    assert_eq!(
        git(&repo_dir, &["config", "--get", "branch.main.description"]),
        "main line"
    );
    assert!(!git_ok(
        &repo_dir,
        &["config", "--get", "branch.main.remote"]
    ));
    assert!(!git_ok(
        &repo_dir,
        &["config", "--get", "branch.main.merge"]
    ));
}

#[test]
fn remote_remove_prefix_stays_within_namespace() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(
        &repo_dir,
        &["remote", "add", "origin", "https://example.com/repo.git"],
    );
    git(
        &repo_dir,
        &["remote", "add", "origin2", "https://example.com/repo2.git"],
    );
    // Create tracking refs for both remotes at HEAD.
    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    git(&repo_dir, &["update-ref", "refs/remotes/origin/main", &head]);
    git(&repo_dir, &["update-ref", "refs/remotes/origin2/main", &head]);
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    repo.remote_remove("origin").unwrap();
    assert!(git_ok(
        &repo_dir,
        &["rev-parse", "--verify", "refs/remotes/origin2/main"]
    ));
    assert!(!git_ok(
        &repo_dir,
        &["rev-parse", "--verify", "refs/remotes/origin/main"]
    ));
}

#[test]
fn network_policy_rejects_unsafe_urls() {
    let policy = TestPolicy::default();
    assert!(nigiri_git::classify_url("https://github.com/a/b.git", &policy).is_ok());
    assert!(nigiri_git::classify_url("http://github.com/a/b.git", &policy).is_err());
    assert!(nigiri_git::classify_url("git://github.com/a/b.git", &policy).is_err());
    assert!(nigiri_git::classify_url("ext::sh -c evil", &policy).is_err());
    assert!(nigiri_git::classify_url("https://user:token@github.com/a/b.git", &policy).is_err());
    let restricted = TestPolicy {
        allow_hosts: false,
        ..Default::default()
    };
    assert!(nigiri_git::classify_url("https://github.com/a/b.git", &restricted).is_err());
    let no_external = TestPolicy {
        external: false,
        ..Default::default()
    };
    assert!(nigiri_git::classify_url("git@github.com:a/b.git", &no_external).is_err());
    assert!(nigiri_git::classify_url("/tmp/some/repo", &no_external).is_err());
    let abs = nigiri_git::classify_url("/tmp/some/repo", &policy).unwrap();
    assert_eq!(abs, nigiri_git::Transport::Local);
    let scp = nigiri_git::classify_url("git@github.com:a/b.git", &policy).unwrap();
    assert_eq!(scp, nigiri_git::Transport::Ssh);
}

#[test]
fn https_remotes_with_private_ip_literals_are_refused() {
    let dir = tmpdir();
    let repo_dir = dir.path().join("repo");
    init_repo(&repo_dir, false);
    git(
        &repo_dir,
        &["remote", "add", "origin", "https://127.0.0.1/repo.git"],
    );
    let repo = nigiri_git::repo::open(&repo_dir, &OpenOptions::default()).unwrap();
    let policy = TestPolicy {
        resolved: Err("blocked: 127.0.0.1 is a private/metadata address".to_owned()),
        ..Default::default()
    };
    let err = repo
        .ls_remote(
            &LsRemoteOptions {
                remote: Some("origin".into()),
                refs: vec![],
                timeout_ms: None,
            },
            Arc::new(policy),
        )
        .unwrap_err();
    assert!(
        matches!(err, nigiri_git::Error::PermissionDenied { message }
            if message.contains("127.0.0.1") && message.contains("private"))
    );
}

#[test]
fn fetch_and_ls_remote_sha1_and_sha256_local() {
    for sha256 in [false, true] {
        let dir = tmpdir();
        let origin_dir = dir.path().join("origin");
        init_repo(&origin_dir, sha256);
        let bare_dir = dir.path().join("origin.git");
        let bare_arg = bare_dir.to_str().unwrap();
        git(&origin_dir, &["clone", "--bare", ".", bare_arg]);
        let work_dir = dir.path().join("work");
        let work_arg = work_dir.to_str().unwrap();
        git(&origin_dir, &["clone", bare_arg, work_arg]);
        let head = git(&origin_dir, &["rev-parse", "HEAD"]);
        // Add a PR-like ref on the bare remote.
        git(&origin_dir, &["update-ref", "refs/pull/7/head", &head]);
        git(
            &origin_dir,
            &["push", "-q", bare_arg, "HEAD:refs/pull/7/head"],
        );
        let repo = nigiri_git::repo::open(&work_dir, &OpenOptions::default()).unwrap();
        let ls = repo
            .ls_remote(
                &LsRemoteOptions {
                    remote: Some("origin".into()),
                    refs: vec!["HEAD".into()],
                    timeout_ms: None,
                },
                policy(),
            )
            .unwrap();
        assert_eq!(
            ls.symrefs.get("HEAD").map(String::as_str),
            Some("refs/heads/main")
        );
        assert_eq!(
            ls.head.map(|id| id.to_string()).as_deref(),
            Some(head.as_str())
        );
        let fetched = repo
            .fetch(
                &FetchOptions {
                    remote: Some("origin".into()),
                    refs: vec!["refs/pull/7/head".into()],
                    ..Default::default()
                },
                policy(),
            )
            .unwrap();
        assert_eq!(
            fetched
                .refs
                .get("refs/pull/7/head")
                .map(|id| id.to_string()),
            Some(head.clone())
        );
        assert!(!work_dir.join(".git/FETCH_HEAD").exists());
        // Default fetch with prune on a removed branch.
        let other_branch = git(&origin_dir, &["rev-parse", "HEAD"]);
        git(&origin_dir, &["checkout", "-q", "-b", "gone"]);
        commit_file(&origin_dir, "gone.txt", "gone\n", "gone");
        git(&origin_dir, &["push", "-q", bare_arg, "gone"]);
        git(&origin_dir, &["checkout", "-q", "main"]);
        repo.fetch(&FetchOptions::default(), policy()).unwrap();
        assert!(repo.ref_oid("refs/remotes/origin/gone").is_ok());
        git(&origin_dir, &["push", "-q", bare_arg, ":gone"]);
        repo.fetch(
            &FetchOptions {
                prune: true,
                ..Default::default()
            },
            policy(),
        )
        .unwrap();
        assert!(!repo.ref_exists("refs/remotes/origin/gone").unwrap());
        assert!(repo.ref_exists("refs/remotes/origin/main").unwrap());
        let _ = other_branch;
        // prune + explicit refs is unsupported.
        assert!(
            repo.fetch(
                &FetchOptions {
                    prune: true,
                    refs: vec!["refs/heads/main".into()],
                    ..Default::default()
                },
                policy(),
            )
            .is_err()
        );
    }
}

#[test]
fn fetch_reports_rejected_reference_updates() {
    use nigiri_git::network::FETCH_REJECTIONS_PREFIX;

    let dir = tmpdir();
    let origin_dir = dir.path().join("origin");
    init_repo(&origin_dir, false);
    let bare_dir = dir.path().join("origin.git");
    let bare_arg = bare_dir.to_str().unwrap();
    git(&origin_dir, &["clone", "--bare", ".", bare_arg]);
    let work_dir = dir.path().join("work");
    let work_arg = work_dir.to_str().unwrap();
    git(&origin_dir, &["clone", bare_arg, work_arg]);
    let repo = nigiri_git::repo::open(&work_dir, &OpenOptions::default()).unwrap();

    let c1 = git(&work_dir, &["rev-parse", "HEAD"]);
    git(&work_dir, &["tag", "v1"]);
    // Move the remote branch to an unrelated root commit and tag it there, so
    // the implicit tag refspec (never forced) must reject the update.
    git(&origin_dir, &["commit", "--amend", "-m", "rewritten"]);
    git(&origin_dir, &["push", "-q", "--force", bare_arg, "HEAD:refs/heads/main"]);
    git(&origin_dir, &["push", "-q", bare_arg, "HEAD:refs/tags/v1"]);
    let c2 = git(&origin_dir, &["rev-parse", "HEAD"]);

    let err = repo.fetch(&FetchOptions::default(), policy()).unwrap_err();
    assert!(
        matches!(&err, nigiri_git::Error::Git { message, .. }
            if message.contains(FETCH_REJECTIONS_PREFIX)
                && message.contains("refs/tags/v1")
                && message.contains("would overwrite existing tag"))
    );
    // The rejected tag kept its local value, while accepted updates were applied.
    assert_eq!(repo.ref_oid("refs/tags/v1").unwrap().to_string(), c1);
    assert_eq!(
        repo.ref_oid("refs/remotes/origin/main").unwrap().to_string(),
        c2
    );
}

#[test]
fn clone_of_empty_remote_leaves_unborn_head() {
    let dir = tmpdir();
    let origin_dir = dir.path().join("origin");
    std::fs::create_dir_all(&origin_dir).unwrap();
    git(&origin_dir, &["init", "-b", "main"]);
    let origin = origin_dir.to_str().unwrap();

    let work = dir.path().join("work");
    let repo =
        nigiri_git::clone_repo(origin, &work, &CloneOptions::default(), policy()).unwrap();
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
    assert!(repo.head().is_err());

    git(&origin_dir, &["config", "user.name", "Test"]);
    git(&origin_dir, &["config", "user.email", "test@example.com"]);
    git_file(&origin_dir, "a.txt", "one\n");
    git(&origin_dir, &["add", "a.txt"]);
    git(&origin_dir, &["commit", "-m", "first"]);
    let c1 = git(&origin_dir, &["rev-parse", "HEAD"]);

    let work2 = dir.path().join("work2");
    let repo2 =
        nigiri_git::clone_repo(origin, &work2, &CloneOptions::default(), policy()).unwrap();
    assert_eq!(repo2.head().unwrap().to_string(), c1);
    assert!(work2.join("a.txt").exists());

    let bare = dir.path().join("bare.git");
    nigiri_git::clone_repo(
        origin,
        &bare,
        &CloneOptions {
            bare: true,
            ..Default::default()
        },
        policy(),
    )
    .unwrap();
    assert!(bare.join("HEAD").exists());
}

#[test]
fn clone_classifies_the_insteadof_rewritten_url() {
    assert!(
        std::env::var_os("NEXTEST").is_some(),
        "sets GIT_CONFIG_GLOBAL, run with cargo nextest"
    );
    let dir = tmpdir();
    let origin_dir = dir.path().join("origin");
    init_repo(&origin_dir, false);
    let global = dir.path().join("gitconfig");
    std::fs::write(
        &global,
        format!(
            "[url \"file://{}\"]\n\tinsteadOf = https://github.com/owner/repo\n",
            origin_dir.display()
        ),
    )
    .unwrap();
    // SAFETY: Nextest runs each test in its own process, before any thread.
    unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &global) };

    let policy = Arc::new(TestPolicy {
        external: false,
        ..Default::default()
    });
    let dest = dir.path().join("work");
    let err = nigiri_git::clone_repo(
        "https://github.com/owner/repo",
        &dest,
        &CloneOptions::default(),
        policy,
    )
    .unwrap_err();
    assert!(
        matches!(&err, nigiri_git::Error::PermissionDenied { message }
            if message.contains("run"))
    );
    assert!(!dest.exists());
}

#[test]
fn clone_interrupt_during_checkout_cleans_up_destination() {
    const FILE_COUNT: usize = 2000;
    let dir = tmpdir();
    let origin_dir = dir.path().join("origin");
    init_repo(&origin_dir, false);
    for i in 0..FILE_COUNT {
        git_file(&origin_dir, &format!("file-{i:04}"), "content\n");
    }
    git(&origin_dir, &["add", "."]);
    git(&origin_dir, &["commit", "-m", "many files"]);

    let dest = dir.path().join("work");
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch_flag = Arc::clone(&flag);
    let first_file = dest.join("file-0000");
    std::thread::spawn(move || {
        for _ in 0..30_000 {
            if first_file.exists() {
                watch_flag.store(true, std::sync::atomic::Ordering::Release);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    let err = nigiri_git::clone_repo_with_interrupt(
        origin_dir.to_str().unwrap(),
        &dest,
        &CloneOptions::default(),
        policy(),
        &flag,
    )
    .unwrap_err();
    assert!(
        matches!(err, nigiri_git::Error::Timeout { .. }),
        "unexpected error: {err:?}"
    );
    assert!(!dest.exists());
}

#[test]
fn clone_destination_checks_and_sha256() {
    for sha256 in [false, true] {
        let dir = tmpdir();
        let origin_dir = dir.path().join("origin");
        init_repo(&origin_dir, sha256);
        let dest = dir.path().join("dest/nested");
        let repo = nigiri_git::clone_repo(
            origin_dir.to_str().unwrap(),
            &dest,
            &Default::default(),
            policy(),
        )
        .unwrap();
        assert_eq!(
            repo.object_format().unwrap(),
            if sha256 { "sha256" } else { "sha1" }
        );
        assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
        assert_eq!(read_file(&dest, "a.txt"), "one\n");
        let non_empty = dir.path().join("nonempty");
        std::fs::create_dir_all(&non_empty).unwrap();
        std::fs::write(non_empty.join("x"), "x").unwrap();
        assert!(
            nigiri_git::clone_repo(
                origin_dir.to_str().unwrap(),
                &non_empty,
                &Default::default(),
                policy(),
            )
            .is_err()
        );
        // Failure into an empty existing directory leaves it empty.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            nigiri_git::clone_repo(
                "https://127.0.0.1:1/nope.git",
                &empty,
                &Default::default(),
                {
                    let p = TestPolicy {
                        resolved: Err("blocked".into()),
                        ..Default::default()
                    };
                    Arc::new(p)
                },
            )
            .is_err()
        );
        assert!(std::fs::read_dir(&empty).unwrap().next().is_none());
    }
}
