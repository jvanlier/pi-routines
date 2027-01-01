use std::{
    env, fs,
    io::Write,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use pi_routines::{definition::validate_file, source::read_committed};

const ROUTINE: &str = "routines/synthetic.md";
const COMMITTED: &str = "+++\nschedule = '* * * * *'\ncwd = '/synthetic'\n+++\nCommitted fixture\n";

fn git(dir: &Path, args: &[&str]) -> String {
    git_with_input(dir, args, "")
}

fn git_with_input(dir: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Synthetic",
            "-c",
            "user.email=synthetic@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim_end().into()
}

fn init(parent: &Path) -> PathBuf {
    let repo = parent.join("same-checkout");
    fs::create_dir_all(repo.join("routines")).unwrap();
    git(&repo, &["init", "-b", "main"]);
    repo
}

fn commit(repo: &Path) -> String {
    git(repo, &["add", "--all"]);
    git(repo, &["commit", "-m", "Synthetic fixture"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn dirty(repo: &Path) {
    let path = repo.join(ROUTINE);
    fs::write(&path, "invalid staged contents\n").unwrap();
    git(repo, &["add", ROUTINE]);
    fs::write(
        &path,
        COMMITTED.replace("Committed fixture", "Dirty fixture"),
    )
    .unwrap();
    fs::write(repo.join("routines/untracked.md"), "not a definition").unwrap();
}

#[test]
fn committed_read_ignores_dirty_and_staged_files_and_linked_head() {
    let temp = tempfile::tempdir().unwrap();
    let repo = init(temp.path());
    fs::write(repo.join(ROUTINE), COMMITTED).unwrap();
    // Neither a nested Markdown file nor another extension is a routine.
    fs::create_dir(repo.join("routines/nested")).unwrap();
    fs::write(repo.join("routines/nested/ignored.md"), "ignored").unwrap();
    fs::write(repo.join("routines/notes.txt"), "ignored").unwrap();
    let revision = commit(&repo);
    let linked = temp.path().join("linked checkout");
    git(
        &repo,
        &["worktree", "add", "-b", "other", linked.to_str().unwrap()],
    );
    fs::write(linked.join(ROUTINE), "invalid other branch").unwrap();
    commit(&linked);
    let indirect = temp.path().join("indirect checkout");
    symlink(&linked, &indirect).unwrap();

    for checkout in [&repo, &indirect] {
        dirty(checkout);
        let before = git(checkout, &["status", "--porcelain=v1"]);
        assert!(before.contains("MM routines/synthetic.md"));
        assert_eq!(
            validate_file(&checkout.join(ROUTINE)).unwrap().body,
            "Dirty fixture\n"
        );
        let snap = read_committed("fixture", checkout).unwrap();
        assert_eq!(snap.common_dir, repo.join(".git").canonicalize().unwrap());
        assert_eq!(snap.revision, revision);
        assert_eq!(snap.definitions.len(), 1);
        assert_eq!(
            snap.definitions[&"fixture:synthetic".parse().unwrap()].body,
            "Committed fixture\n"
        );
        assert_eq!(git(checkout, &["status", "--porcelain=v1"]), before);
    }
    assert_eq!(git(&linked, &["branch", "--show-current"]), "other");
}

#[test]
fn tree_paths_are_root_relative_even_with_core_worktree() {
    // Re-enter this test in a child to change cwd without disturbing parallel tests.
    if let Some(repo) = env::var_os("PI_ROUTINES_TEST_CHECKOUT") {
        let snap = read_committed("fixture", Path::new(&repo)).unwrap();
        assert_eq!(snap.definitions.keys().next().unwrap().name(), "synthetic");
        assert_eq!(snap.definitions.len(), 1);
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let repo = init(temp.path());
    fs::write(repo.join(ROUTINE), COMMITTED).unwrap();
    let sub = repo.join("sub");
    fs::create_dir_all(sub.join("routines")).unwrap();
    fs::write(sub.join("routines/decoy.md"), COMMITTED).unwrap();
    commit(&repo);
    git(&repo, &["config", "core.worktree", repo.to_str().unwrap()]);
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "tree_paths_are_root_relative_even_with_core_worktree",
        ])
        .current_dir(&sub)
        .env("PI_ROUTINES_TEST_CHECKOUT", &repo)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    let error = read_committed("fixture", &sub).err().unwrap();
    assert!(format!("{error:#}").contains("root of a Git working tree"));
}

#[test]
fn same_checkout_basename_and_filename_are_namespaced_by_explicit_alias() {
    let temp = tempfile::tempdir().unwrap();
    let first = init(&temp.path().join("first"));
    let second = init(&temp.path().join("second"));
    for repo in [&first, &second] {
        fs::write(repo.join(ROUTINE), COMMITTED).unwrap();
        commit(repo);
    }
    let a = read_committed("source-a", &first).unwrap();
    let b = read_committed("source-b", &second).unwrap();
    assert_ne!(a.common_dir, b.common_dir);
    assert_eq!(
        a.definitions.keys().next().unwrap().to_string(),
        "source-a:synthetic"
    );
    assert_eq!(
        b.definitions.keys().next().unwrap().to_string(),
        "source-b:synthetic"
    );
    assert!(
        a.definitions
            .keys()
            .all(|id| !b.definitions.contains_key(id))
    );
    assert!(read_committed("bad:alias", &first).is_err());
}

fn assert_rejected(repo: &Path, revision: &str, path: &str, reason: &str) {
    let error = read_committed("fixture", repo)
        .err()
        .expect("reject source");
    let message = format!("{error:#}");
    for expected in ["fixture", revision, path, reason] {
        assert!(
            message.contains(expected),
            "{message:?} does not contain {expected:?}"
        );
    }
}

#[test]
fn rejects_missing_directory_symlinks_invalid_stems_and_bad_blobs() {
    let temp = tempfile::tempdir().unwrap();
    let repo = init(temp.path());
    fs::write(repo.join("ignored.md"), COMMITTED).unwrap();
    let revision = commit(&repo);
    assert_rejected(&repo, &revision, "routines/", "missing directory");

    fs::remove_dir(repo.join("routines")).unwrap();
    symlink("ignored.md", repo.join("routines")).unwrap();
    let revision = commit(&repo);
    assert_rejected(&repo, &revision, "routines/", "symlink");

    fs::remove_file(repo.join("routines")).unwrap();
    fs::create_dir(repo.join("routines")).unwrap();
    symlink("../ignored.md", repo.join(ROUTINE)).unwrap();
    let local_error = validate_file(&repo.join(ROUTINE)).err().unwrap();
    assert!(format!("{local_error:#}").contains("symlink"));
    let revision = commit(&repo);
    assert_rejected(&repo, &revision, ROUTINE, "symlink");

    fs::remove_file(repo.join(ROUTINE)).unwrap();
    fs::write(repo.join("routines/Invalid.md"), COMMITTED).unwrap();
    let revision = commit(&repo);
    assert_rejected(&repo, &revision, "routines/Invalid.md", "filename stem");

    fs::remove_file(repo.join("routines/Invalid.md")).unwrap();
    fs::write(repo.join(ROUTINE), "+++\nwrong\n+++\nBody").unwrap();
    let revision = commit(&repo);
    assert_rejected(&repo, &revision, ROUTINE, "line 2");
}

#[test]
fn rejects_duplicate_ids_in_a_committed_tree() {
    let temp = tempfile::tempdir().unwrap();
    let repo = init(temp.path());
    fs::write(repo.join(ROUTINE), COMMITTED).unwrap();
    let initial = commit(&repo);
    let blob = git(&repo, &["rev-parse", &format!("HEAD:{ROUTINE}")]);
    let line = format!("100644 blob {blob}\tsynthetic.md\n");
    let routines = git_with_input(&repo, &["mktree"], &line.repeat(2));
    let root = git_with_input(
        &repo,
        &["mktree"],
        &format!("040000 tree {routines}\troutines\n"),
    );
    let revision = git(
        &repo,
        &[
            "commit-tree",
            &root,
            "-p",
            &initial,
            "-m",
            "Conflicting fixture",
        ],
    );
    git(&repo, &["update-ref", "refs/heads/main", &revision]);
    assert_rejected(
        &repo,
        &revision,
        ROUTINE,
        "duplicate routine ID fixture:synthetic",
    );
}

#[test]
fn requires_local_main_without_fallback_to_a_tag_or_remote_tracking_ref() {
    let temp = tempfile::tempdir().unwrap();
    let repo = init(temp.path());
    fs::write(repo.join(ROUTINE), COMMITTED).unwrap();
    let revision = commit(&repo);
    git(&repo, &["branch", "-m", "other"]);
    git(
        &repo,
        &["update-ref", "refs/remotes/origin/main", &revision],
    );
    git(&repo, &["tag", "refs/heads/main"]);
    git(&repo, &["update-ref", "refs/heads/main/nested", &revision]);
    assert_rejected(&repo, "refs/heads/main", "fixture", "pin local");
    git(&repo, &["update-ref", "-d", "refs/heads/main/nested"]);
    git(
        &repo,
        &["symbolic-ref", "refs/heads/main", "refs/heads/other"],
    );
    assert_rejected(&repo, "refs/heads/main", "fixture", "direct commit ref");
}
