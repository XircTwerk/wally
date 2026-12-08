//! Contains helpers for wrangling git2.
//!
//! A good source of ideas for how we should be interacting with Git is
//! contained in Cargo's `git/utils.rs`:
//! https://github.com/rust-lang/cargo/blob/master/src/cargo/sources/git/utils.rs

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, format_err};
use git2::build::RepoBuilder;
use git2::{
    Cred, CredentialType, FetchOptions, RemoteCallbacks, Repository, RepositoryInitOptions,
};
use url::Url;
use walkdir::WalkDir;

/// Based roughly on Cargo's approach to handling authentication, but very pared
/// down.
///
/// https://github.com/rust-lang/cargo/blob/79b397d72c557eb6444a2ba0dc00a211a226a35a/src/cargo/sources/git/utils.rs#L588
fn make_credentials_callback(
    access_token: Option<String>,
    config: &git2::Config,
) -> impl (FnMut(&str, Option<&str>, CredentialType) -> Result<Cred, git2::Error>) + '_ {
    let mut cred_helper_tried = false;
    let mut token_tried = false;

    move |url, username, allowed_types| {
        if allowed_types.contains(CredentialType::USER_PASS_PLAINTEXT) {
            if let Some(token) = &access_token {
                if !token_tried {
                    token_tried = true;
                    return Cred::userpass_plaintext(&token, "");
                }
            } else {
                if !cred_helper_tried {
                    cred_helper_tried = true;
                    return Cred::credential_helper(config, url, username);
                }
            }
        }

        if allowed_types.contains(CredentialType::DEFAULT) {
            return Cred::default();
        }

        Err(git2::Error::from_str("no authentication available"))
    }
}

/// We want to use a mock repo in tests but we don't want have to manually initialise it
/// or manage commiting new files. This method will ensure the test repo is a valid git repo
/// with all files commited to the main branch. Typically test-registries/primary-registry/index.
pub fn init_test_repo(path: &Path) -> anyhow::Result<()> {
    // If tests previous ran then this may already be a repo however we want to start fresh
    if path.join(".git").exists() {
        fs_err::remove_dir_all(path.join(".git"))?;
    }

    let repository = Repository::init_opts(
        path,
        RepositoryInitOptions::new().initial_head("refs/heads/main"),
    )?;
    let mut git_index = repository.index()?;

    for entry in WalkDir::new(path).min_depth(1) {
        let entry = entry?;
        let relative_path = entry.path().strip_prefix(path)?;

        if !relative_path.starts_with(".git") && entry.file_type().is_file() {
            // git add $file
            git_index.add_path(relative_path)?;
        }
    }

    // git commit -m "..."
    let sig = git2::Signature::now("PackageUser", "PackageUser@localhost")?;
    let tree = repository.find_tree(git_index.write_tree()?)?;

    repository.commit(
        Some("HEAD"),
        &sig,
        &sig,
        "Commit all files in test repo",
        &tree,
        &[],
    )?;

    Ok(())
}

/// Cross-process lock for one shared package-index checkout.
///
/// The lock file lives next to the checkout (`<checkout>.lock`), not inside
/// it. `open_or_clone` deletes the checkout when it cannot be opened, which
/// would remove a lock stored in that directory and release it.
#[must_use = "the package index stays locked only while this value is alive"]
pub(crate) struct IndexLock {
    _file: fs_err::File,
}

impl IndexLock {
    /// Block until this process exclusively owns the checkout at `index_path`.
    pub(crate) fn exclusive(index_path: &Path) -> anyhow::Result<Self> {
        Self::acquire(index_path, true)
    }

    /// Block until this process can read the checkout at `index_path`.
    ///
    /// Shared locks run alongside other readers and wait for an exclusive lock
    /// to be released, so one install can read package files while another is
    /// not cloning or fetching.
    pub(crate) fn shared(index_path: &Path) -> anyhow::Result<Self> {
        Self::acquire(index_path, false)
    }

    fn acquire(index_path: &Path, exclusive: bool) -> anyhow::Result<Self> {
        let lock_path = index_lock_path(index_path);
        if let Some(parent) = lock_path.parent() {
            fs_err::create_dir_all(parent)?;
        }

        // Read and write so the same file supports both shared and exclusive locks.
        let file = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&lock_path)
            .with_context(|| {
                format!("failed to open package index lock {}", lock_path.display())
            })?;

        let locked = if exclusive {
            file.file().try_lock()
        } else {
            file.file().try_lock_shared()
        };

        match locked {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                if exclusive {
                    log::info!("Waiting for another process to finish using the package index...");
                }

                let result = if exclusive {
                    file.file().lock()
                } else {
                    file.file().lock_shared()
                };
                result.with_context(|| {
                    format!("failed to lock package index {}", index_path.display())
                })?;
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| {
                    format!("failed to lock package index {}", index_path.display())
                });
            }
        }

        Ok(Self { _file: file })
    }
}

pub(crate) fn index_lock_path(index_path: &Path) -> PathBuf {
    let mut name = index_path
        .file_name()
        .unwrap_or(std::ffi::OsStr::new("index"))
        .to_os_string();
    name.push(".lock");
    index_path.with_file_name(name)
}

/// Open the index checkout at `path`, cloning `url` into it when the
/// directory is not already a repository.
///
/// `lock` must be an exclusive `IndexLock` for `path`, held for the whole
/// call. A failed open deletes `path` before cloning. Without that lock, a
/// process that arrives mid-clone treats the half-written directory as
/// corrupt, deletes it, and starts a second clone in the same place.
pub(crate) fn open_or_clone(
    access_token: Option<String>,
    url: &Url,
    path: &Path,
    _lock: &IndexLock,
) -> anyhow::Result<Repository> {
    let repo = match Repository::open(path) {
        Ok(repo) => repo,
        Err(_) => {
            // Safe only while the caller holds `lock`: nobody else is writing
            // this checkout, so deleting a broken one cannot clobber a clone
            // that is still in progress.
            if let Err(err) = fs_err::remove_dir_all(path) {
                // If we were unable to remove the directory because it
                // wasn't found, that's fine! We didn't want it here
                // anyways.
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err.into());
                }
            }

            fs_err::create_dir_all(path)?;
            clone(access_token, url, path)
                .with_context(|| format!("Error cloning Git repository {}", url))?
        }
    };

    Ok(repo)
}

pub fn clone(access_token: Option<String>, url: &Url, into: &Path) -> anyhow::Result<Repository> {
    let git_config = git2::Config::open_default()?;

    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(make_credentials_callback(access_token, &git_config));

    let mut fetch_options = FetchOptions::new();
    fetch_options.remote_callbacks(callbacks);

    let mut builder = RepoBuilder::new();
    builder.fetch_options(fetch_options);

    let repo = builder.clone(url.as_str(), into)?;
    Ok(repo)
}

pub(crate) fn commit_and_push(
    repository: &Repository,
    access_token: Option<String>,
    message: &str,
    index_path: &Path,
    modified_file: &Path,
    _lock: &IndexLock,
) -> anyhow::Result<()> {
    let git_config = git2::Config::open_default()?;

    // libgit2 only accepts a relative path
    let relative_path = modified_file.strip_prefix(&index_path).with_context(|| {
        format!(
            "Path {} was not relative to package path {}",
            modified_file.display(),
            index_path.display()
        )
    })?;

    // git add $file
    let mut index = repository.index()?;
    index.add_path(relative_path)?;
    index.write()?;
    let tree_id = index.write_tree()?;
    let tree = repository.find_tree(tree_id)?;

    // git commit -m "..."
    let head = repository.head()?;
    let parent = repository.find_commit(head.target().unwrap())?;
    let sig = git2::Signature::now("PackageUser", "PackageUser@localhost")?;
    repository.commit(Some("HEAD"), &sig, &sig, &message, &tree, &[&parent])?;

    // git push
    let mut ref_status = Ok(());
    let mut callback_called = false;
    {
        let mut origin = repository.find_remote("origin")?;
        let mut callbacks = RemoteCallbacks::new();
        callbacks.credentials(make_credentials_callback(access_token, &git_config));
        callbacks.push_update_reference(|refname, status| {
            assert_eq!(refname, "refs/heads/main");
            if let Some(s) = status {
                ref_status = Err(format_err!("failed to push a ref: {}", s))
            }
            callback_called = true;
            Ok(())
        });
        let mut opts = git2::PushOptions::new();
        opts.remote_callbacks(callbacks);
        origin.push(&["refs/heads/main"], Some(&mut opts))?;
    }

    if !callback_called {
        bail!("update_reference callback was not called");
    }

    ref_status
}

/// Fetch `main` and hard-reset the checkout to it.
///
/// `lock` must be an exclusive `IndexLock` for this repository. Concurrent
/// fetches into one working tree corrupt it the same way overlapping clones do.
pub(crate) fn update_index(
    access_token: Option<String>,
    repository: &Repository,
    _lock: &IndexLock,
) -> anyhow::Result<()> {
    let git_config = git2::Config::open_default()?;

    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(make_credentials_callback(access_token, &git_config));

    let mut fetch_options = FetchOptions::new();
    fetch_options.remote_callbacks(callbacks);

    repository
        .find_remote("origin")?
        .fetch(&["main"], Some(&mut fetch_options), None)
        .with_context(|| format!("could not fetch Git repository"))?;

    let mut options = git2::build::CheckoutBuilder::new();
    options.force();

    // "git reset --hard" to the latest commit in the remote repo
    let commit = repository.find_reference("FETCH_HEAD")?.peel_to_commit()?;
    repository
        .reset(
            &commit.into_object(),
            git2::ResetType::Hard,
            Some(&mut options),
        )
        .with_context(|| format!("could not reset git repo to fetch_head"))?;

    Ok(())
}
