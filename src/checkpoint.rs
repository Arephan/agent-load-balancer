//! A snapshot of the project before work is handed to another agent.
//!
//! The snapshot is a commit stored under `refs/alb/checkpoints/`. Making it
//! does not touch the branch, the staging area or any file, so the user's
//! own git state is exactly as it was. `git checkout <sha> -- .` brings a
//! snapshot back.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Records every tracked and untracked file (ignored files aside) as a
/// commit under `refs/alb/checkpoints/<name>`. Returns its short id.
pub fn snapshot(repo: &Path, scratch: &Path, name: &str, message: &str) -> Result<String> {
    // A staging area of alb's own, so the user's is never written to.
    let index = scratch.join(format!("alb-checkpoint-{}-{name}.index", std::process::id()));
    let git = |args: &[&str], own_index: bool| -> Result<String> {
        let mut command = Command::new("git");
        command.arg("-C").arg(repo).args(args);
        // The snapshot is alb's, and says so; the user's name stays off it.
        for (key, value) in [("NAME", "alb"), ("EMAIL", "alb@localhost")] {
            command.env(format!("GIT_AUTHOR_{key}"), value).env(format!("GIT_COMMITTER_{key}"), value);
        }
        if own_index {
            command.env("GIT_INDEX_FILE", &index);
        }
        let output = command.output().context("cannot run git")?;
        if !output.status.success() {
            bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };

    let user_index = git(&["rev-parse", "--path-format=absolute", "--git-path", "index"], false)?;
    let head = git(&["rev-parse", "--verify", "-q", "HEAD"], false).ok().filter(|id| !id.is_empty());

    // Start from a copy of the user's staging area: git then only re-reads
    // files that changed, which keeps this quick in a large project.
    let _ = std::fs::remove_file(&index);
    if std::fs::copy(&user_index, &index).is_err()
        && let Some(head) = &head
    {
        git(&["read-tree", head], true)?;
    }
    let result = (|| {
        git(&["add", "-A"], true)?;
        let tree = git(&["write-tree"], true)?;
        let commit = match &head {
            Some(head) => git(&["commit-tree", &tree, "-p", head, "-m", message], false)?,
            None => git(&["commit-tree", &tree, "-m", message], false)?,
        };
        git(&["update-ref", &format!("refs/alb/checkpoints/{name}"), &commit], false)?;
        Ok(commit.chars().take(7).collect())
    })();
    let _ = std::fs::remove_file(&index);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testdir::TestDir;
    use std::fs;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_with_work_in_progress() -> (TestDir, std::path::PathBuf) {
        let dir = TestDir::new("checkpoint");
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("tracked.txt"), "committed\n").unwrap();
        fs::write(repo.join(".gitignore"), "secret.env\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        fs::write(repo.join("tracked.txt"), "edited by the agent\n").unwrap();
        fs::write(repo.join("new.txt"), "made by the agent\n").unwrap();
        fs::write(repo.join("staged.txt"), "staged by the user\n").unwrap();
        fs::write(repo.join("secret.env"), "KEY=1\n").unwrap();
        git(&repo, &["add", "staged.txt"]);
        (dir, repo)
    }

    #[test]
    fn the_snapshot_holds_the_work_in_progress() {
        let (dir, repo) = repo_with_work_in_progress();
        let id = snapshot(&repo, dir.path(), "t1", "alb: before handoff").unwrap();
        assert!(id.len() >= 7, "{id}");
        let stored = git(&repo, &["rev-parse", "refs/alb/checkpoints/t1"]);
        assert!(stored.starts_with(&id), "{stored} vs {id}");
        assert_eq!(git(&repo, &["show", "refs/alb/checkpoints/t1:tracked.txt"]), "edited by the agent");
        assert_eq!(git(&repo, &["show", "refs/alb/checkpoints/t1:new.txt"]), "made by the agent");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "refs/alb/checkpoints/t1"]), "alb: before handoff");
        assert_eq!(git(&repo, &["rev-parse", "refs/alb/checkpoints/t1^"]), git(&repo, &["rev-parse", "HEAD"]));
    }

    #[test]
    fn ignored_files_stay_out_of_the_snapshot() {
        let (dir, repo) = repo_with_work_in_progress();
        snapshot(&repo, dir.path(), "t1", "m").unwrap();
        let files = git(&repo, &["ls-tree", "-r", "--name-only", "refs/alb/checkpoints/t1"]);
        assert!(!files.contains("secret.env"), "{files}");
    }

    #[test]
    fn the_users_own_git_state_is_left_exactly_as_it_was() {
        let (dir, repo) = repo_with_work_in_progress();
        let before = (
            git(&repo, &["rev-parse", "HEAD"]),
            git(&repo, &["status", "--porcelain"]),
            git(&repo, &["branch", "--show-current"]),
        );
        snapshot(&repo, dir.path(), "t1", "m").unwrap();
        let after = (
            git(&repo, &["rev-parse", "HEAD"]),
            git(&repo, &["status", "--porcelain"]),
            git(&repo, &["branch", "--show-current"]),
        );
        assert_eq!(before, after);
        assert!(before.1.contains("A  staged.txt") && before.1.contains("?? new.txt"), "{}", before.1);
        assert_eq!(fs::read_to_string(repo.join("tracked.txt")).unwrap(), "edited by the agent\n");
    }

    #[test]
    fn a_repository_without_any_commit_can_be_snapshotted() {
        let dir = TestDir::new("checkpoint");
        let repo = dir.path().join("fresh");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "first file\n").unwrap();
        snapshot(&repo, dir.path(), "t0", "m").unwrap();
        assert_eq!(git(&repo, &["show", "refs/alb/checkpoints/t0:a.txt"]), "first file");
    }

    #[test]
    fn a_folder_that_is_not_a_repository_is_an_error() {
        let dir = TestDir::new("checkpoint");
        assert!(snapshot(dir.path(), dir.path(), "t1", "m").is_err());
    }
}
