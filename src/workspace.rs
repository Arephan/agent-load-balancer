//! Where a project's shared memory lives on disk.

use std::io;
use std::path::{Path, PathBuf};

/// The folder alb was started in, and where alb keeps that project's
/// transcript and state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    /// The folder alb was started in. Agents run here.
    pub cwd: PathBuf,
    /// The git repository that folder belongs to. The home folder never
    /// counts, even when it is a repository: alb must not add files to it.
    pub repo_root: Option<PathBuf>,
    /// `<repo>/.alb` inside a repository, so agents can read it with a
    /// relative path. Elsewhere `~/.alb/projects/<name>`, so stray folders
    /// are not littered.
    pub data_dir: PathBuf,
}

impl Workspace {
    pub fn discover(cwd: &Path, home: &Path) -> Workspace {
        let mut repo_root = None;
        let mut dir = Some(cwd);
        while let Some(candidate) = dir {
            if candidate == home || candidate.parent().is_none() {
                break;
            }
            // `.git` is a folder in a normal clone and a file in a worktree.
            if candidate.join(".git").exists() {
                repo_root = Some(candidate.to_path_buf());
                break;
            }
            dir = candidate.parent();
        }
        let data_dir = match &repo_root {
            Some(root) => root.join(".alb"),
            None => home.join(".alb").join("projects").join(slug(cwd)),
        };
        Workspace { cwd: cwd.to_path_buf(), repo_root, data_dir }
    }

    /// Creates the data folder. Inside a repository it also adds a
    /// `.gitignore` so transcripts are never committed by accident.
    pub fn prepare(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        if self.repo_root.is_some() {
            let ignore = self.data_dir.join(".gitignore");
            if !ignore.exists() {
                std::fs::write(ignore, "*\n")?;
            }
        }
        Ok(())
    }
}

/// A folder name made from a path: every character that is not a letter or
/// digit becomes `-` (the same rule Claude Code uses for its project folders).
pub fn slug(path: &Path) -> String {
    path.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

#[cfg(test)]
pub(crate) mod testdir {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A fresh empty folder that is removed when dropped.
    pub struct TestDir(pub PathBuf);

    impl TestDir {
        pub fn new(label: &str) -> TestDir {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("alb-test-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TestDir(dir.canonicalize().unwrap())
        }
        pub fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testdir::TestDir;
    use super::*;
    use std::fs;

    #[test]
    fn inside_a_repository_data_lives_in_the_repository() {
        let home = TestDir::new("home");
        let repo = home.path().join("code/app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("src/deep")).unwrap();
        let ws = Workspace::discover(&repo.join("src/deep"), home.path());
        assert_eq!(ws.repo_root.as_deref(), Some(repo.as_path()));
        assert_eq!(ws.data_dir, repo.join(".alb"));
        assert_eq!(ws.cwd, repo.join("src/deep"));
    }

    #[test]
    fn a_git_worktree_marker_file_counts_as_a_repository() {
        let home = TestDir::new("home");
        let repo = home.path().join("wt");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(Workspace::discover(&repo, home.path()).repo_root.as_deref(), Some(repo.as_path()));
    }

    #[test]
    fn outside_a_repository_data_lives_under_the_home_alb_folder() {
        let home = TestDir::new("home");
        let dir = home.path().join("Downloads/stuff");
        fs::create_dir_all(&dir).unwrap();
        let ws = Workspace::discover(&dir, home.path());
        assert_eq!(ws.repo_root, None);
        assert_eq!(ws.data_dir, home.path().join(".alb/projects").join(slug(&dir)));
    }

    #[test]
    fn the_home_folder_is_never_treated_as_a_repository() {
        let home = TestDir::new("home");
        fs::create_dir_all(home.path().join(".git")).unwrap();
        let sub = home.path().join("notes");
        fs::create_dir_all(&sub).unwrap();
        for dir in [home.path().to_path_buf(), sub] {
            let ws = Workspace::discover(&dir, home.path());
            assert_eq!(ws.repo_root, None, "{dir:?}");
            assert!(ws.data_dir.starts_with(home.path().join(".alb/projects")), "{:?}", ws.data_dir);
        }
    }

    #[test]
    fn slug_replaces_everything_but_letters_and_digits() {
        assert_eq!(slug(Path::new("/Users/jo doe/my.app_2")), "-Users-jo-doe-my-app-2");
    }

    #[test]
    fn prepare_creates_the_folder_and_keeps_it_out_of_git_inside_a_repository() {
        let home = TestDir::new("home");
        let repo = home.path().join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let ws = Workspace::discover(&repo, home.path());
        ws.prepare().unwrap();
        assert_eq!(fs::read_to_string(repo.join(".alb/.gitignore")).unwrap(), "*\n");
        // a second run leaves a file the user changed alone
        fs::write(repo.join(".alb/.gitignore"), "transcript.md\n").unwrap();
        ws.prepare().unwrap();
        assert_eq!(fs::read_to_string(repo.join(".alb/.gitignore")).unwrap(), "transcript.md\n");
    }

    #[test]
    fn prepare_outside_a_repository_writes_no_gitignore() {
        let home = TestDir::new("home");
        let dir = home.path().join("scratch");
        fs::create_dir_all(&dir).unwrap();
        let ws = Workspace::discover(&dir, home.path());
        ws.prepare().unwrap();
        assert!(ws.data_dir.is_dir());
        assert!(!ws.data_dir.join(".gitignore").exists());
    }
}
