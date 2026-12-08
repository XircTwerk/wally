use std::collections::HashMap;
use std::io::{BufReader, ErrorKind, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, anyhow};
use fs_err::{File, OpenOptions, create_dir_all};
use git2::Repository;
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use url::Url;

use crate::git_util;
use crate::manifest::Manifest;
use crate::package_name::PackageName;

/// Configuration contained in the index's `config.json` file.
#[derive(Debug, Serialize, Deserialize)]
pub struct PackageIndexConfig {
    pub api: Url,
    pub github_oauth_id: Option<String>,

    #[serde(default)]
    pub fallback_registries: Vec<String>,
}

pub struct PackageIndex {
    /// URL of the remote index.
    url: Url,

    /// The path to the contents of the index, where we can retrieve packages.
    path: PathBuf,

    /// A Git repository handle that we can use to perform operations on the
    /// index repository, like updating or clearing it.
    repository: Mutex<Repository>,

    /// A cache that contains all of the packages we've queried so far. This
    /// cache is never emptied.
    package_cache: Mutex<HashMap<PackageName, Arc<PackageMetadata>>>,

    /// A GitHub Personal Access Token to use before trying the machine's local
    /// configuration.
    access_token: Option<String>,

    /// If this index is contained in a temporary location, like when running
    /// tests or a registry server, hold onto it here so that it'll be dropped
    /// at the right time.
    #[allow(unused)]
    temp_dir: Option<TempDir>,
}

impl PackageIndex {
    pub fn new(index_url: &Url, access_token: Option<String>) -> anyhow::Result<Self> {
        let path = index_path(index_url)?;
        // Hold the lock across clone and the first fetch. Releasing it in
        // between would let another process fetch into a checkout this one
        // is still creating.
        let lock = git_util::IndexLock::exclusive(&path)?;
        let repository = git_util::open_or_clone(access_token.clone(), index_url, &path, &lock)?;

        let index = Self {
            url: index_url.clone(),
            path,
            repository: Mutex::new(repository),
            package_cache: Mutex::new(HashMap::new()),
            access_token,
            temp_dir: None,
        };

        index.update_unlocked(&lock)?;
        Ok(index)
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn new_temp(index_url: &Url, access_token: Option<String>) -> anyhow::Result<Self> {
        let temp_dir = tempfile::tempdir()?;
        let path = temp_dir.path().to_owned();
        let lock = git_util::IndexLock::exclusive(&path)?;
        let repository = git_util::open_or_clone(access_token.clone(), index_url, &path, &lock)?;

        let index = Self {
            url: index_url.clone(),
            path,
            repository: Mutex::new(repository),
            package_cache: Mutex::new(HashMap::new()),
            access_token,
            temp_dir: Some(temp_dir),
        };

        index.update_unlocked(&lock)?;
        Ok(index)
    }

    pub fn update(&self) -> anyhow::Result<()> {
        // Take the file lock before the repository mutex. Every other method
        // uses that order; the reverse deadlocks against publish.
        let lock = self.lock_exclusive()?;
        self.update_unlocked(&lock)
    }

    fn update_unlocked(&self, lock: &git_util::IndexLock) -> anyhow::Result<()> {
        let repository = self.repository.lock().unwrap();

        log::info!(
            "Updating package index {}...",
            repository.find_remote("origin")?.url().unwrap()
        );
        git_util::update_index(self.access_token.clone(), &repository, lock)
            .with_context(|| format!("could not update package index"))?;

        Ok(())
    }

    pub fn config(&self) -> anyhow::Result<PackageIndexConfig> {
        let _lock = self.lock_shared()?;
        let config_path = self.path.join("config.json");
        let contents = fs_err::read_to_string(config_path)?;
        Ok(serde_json::from_str(&contents)?)
    }

    /// Publish a package to the local copy of the index and attempt to push it
    /// to the remote index, allowing a certain number of retries.
    ///
    /// Note that this method does not interact with any remote registry
    /// servers; it's intended for use with local registries or in the
    /// implementation of the registry server itself.
    pub fn publish(&self, manifest: &Manifest) -> anyhow::Result<()> {
        let lock = self.lock_exclusive()?;
        let repo = self.repository.lock().unwrap();
        let package_path = self.package_path(&manifest.package.name);

        // This package might not exist yet, so create its containing directory.
        create_dir_all(package_path.parent().unwrap())?;

        {
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .open(&package_path)?;

            // Package entries are newline-delimited JSON files. We assume here
            // that the file is empty or already ends in a newline.
            let mut entry = serde_json::to_string(&manifest)?;
            entry.push('\n');
            file.write_all(entry.as_bytes())?;
        }

        git_util::commit_and_push(
            &repo,
            self.access_token.clone(),
            &format!("Publish {}", manifest.package_id()),
            &self.path,
            &package_path,
            &lock,
        )?;

        // Blow away the cache for this package, since we've now modified the
        // underlying file.
        let mut package_cache = self.package_cache.lock().unwrap();
        package_cache.remove(&manifest.package.name);

        Ok(())
    }

    /// Read the list of versions for a package from the index.
    pub fn get_package_metadata(&self, name: &PackageName) -> anyhow::Result<Arc<PackageMetadata>> {
        if let Some(metadata) = self.package_cache.lock().unwrap().get(name) {
            return Ok(Arc::clone(metadata));
        }

        // Lock the checkout before the cache. update/publish take the file
        // lock and then the cache mutex; holding the cache while waiting for
        // the file lock would deadlock with them.
        let _lock = self.lock_shared()?;
        let mut package_cache = self.package_cache.lock().unwrap();

        if let Some(metadata) = package_cache.get(name) {
            Ok(Arc::clone(metadata))
        } else {
            let package_path = self.package_path(name);

            // Construct a buffered file reader, with a nice error message in the
            // event of failure. We might want to return a structured error from
            // this method in the future to distinguish between general I/O errors
            // and a package not existing.
            let file = File::open(&package_path)
                .with_context(|| format!("could not open package {} from index", name))?;
            let file = BufReader::new(file);

            // Read all of the manifests from the package file.
            //
            // Entries into the index are stored as JSON Lines. This block will
            // either parse all of the entries, or fail with a single error.
            let manifest_stream: Result<Vec<Manifest>, serde_json::Error> =
                serde_json::Deserializer::from_reader(file)
                    .into_iter::<Manifest>()
                    .collect();

            let mut versions = manifest_stream
                .with_context(|| format!("could not parse package index entry for {}", name))?;

            versions.sort_by(|a, b| b.package.version.cmp(&a.package.version));

            let metadata = Arc::new(PackageMetadata { versions });
            package_cache.insert(name.clone(), Arc::clone(&metadata));

            Ok(metadata)
        }
    }

    /// Read the list of owners for a scope from the index
    pub fn get_scope_owners(&self, scope: &str) -> anyhow::Result<Vec<u64>> {
        let _lock = self.lock_shared()?;
        self.read_scope_owners(scope)
    }

    fn read_scope_owners(&self, scope: &str) -> anyhow::Result<Vec<u64>> {
        let mut path = self.path.clone();
        path.push(scope);
        path.push("owners.json");

        match File::open(path) {
            Ok(file) => serde_json::from_reader(file)
                .with_context(|| format!("could not parse owner file for scope {}", scope)),

            Err(error) => match error.kind() {
                ErrorKind::NotFound => Ok(Vec::new()),
                _ => Err(error)
                    .with_context(|| format!("failed to read owner file for scope {}", scope)),
            },
        }
    }

    /// Check if a user id is present in the owners.json file for a scope
    pub fn is_scope_owner(&self, scope: &str, user_id: &u64) -> anyhow::Result<bool> {
        let owners = self.get_scope_owners(scope)?;
        Ok(owners.iter().any(|owner| owner == user_id))
    }

    /// Add an owner to a scope's owner file
    /// Similar to publish, this first applies the change to our local copy
    /// and then attempts to push it to the remote index
    pub fn add_scope_owner(&self, scope: &str, owner_id: &u64) -> anyhow::Result<()> {
        let lock = self.lock_exclusive()?;
        let repo = self.repository.lock().unwrap();
        let mut path = self.path.clone();

        // This scope might not exist yet
        path.push(scope);
        create_dir_all(&path)?;
        path.push("owners.json");

        {
            let mut owners = self.read_scope_owners(scope)?;
            let mut file = OpenOptions::new().write(true).create(true).open(&path)?;

            owners.push(*owner_id);
            file.write_all(serde_json::to_string(&owners)?.as_bytes())?;
        }

        git_util::commit_and_push(
            &repo,
            self.access_token.clone(),
            &format!("Add owner for {}/*", scope),
            &self.path,
            &path,
            &lock,
        )?;

        Ok(())
    }

    fn lock_exclusive(&self) -> anyhow::Result<git_util::IndexLock> {
        git_util::IndexLock::exclusive(&self.path)
    }

    fn lock_shared(&self) -> anyhow::Result<git_util::IndexLock> {
        git_util::IndexLock::shared(&self.path)
    }

    fn package_path(&self, name: &PackageName) -> PathBuf {
        // Each package has all of its versions stored in a folder based on its
        // scope and name.
        let mut package_path = self.path.clone();
        package_path.push(name.scope());
        package_path.push(name.name());
        package_path
    }
}

#[derive(Default, Serialize)]
pub struct PackageMetadata {
    pub versions: Vec<Manifest>,
}

fn index_path(index_url: &Url) -> anyhow::Result<PathBuf> {
    let registry_name = match (index_url.domain(), index_url.scheme()) {
        (Some(domain), _) => domain,
        (None, "file") => "local-registry",
        _ => "unknown",
    };

    let hash = blake3::hash(index_url.to_string().as_bytes());
    let hash_hex = hex::encode(&hash.as_bytes()[..8]);
    let ident = format!("{}-{}", registry_name, hash_hex);

    let path = dirs::cache_dir()
        .ok_or_else(|| anyhow!("could not find cache directory"))?
        .join("wally")
        .join("index")
        .join(ident);

    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::thread;

    use super::*;

    struct RemoveIndex {
        checkout: PathBuf,
    }

    impl Drop for RemoveIndex {
        fn drop(&mut self) {
            let lock_path = git_util::index_lock_path(&self.checkout);
            let _ = fs_err::remove_dir_all(&self.checkout);
            let _ = fs_err::remove_file(lock_path);
        }
    }

    fn open_concurrently(url: &Url, count: usize) -> Result<(), Vec<String>> {
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            let url = url.clone();
            handles.push(thread::spawn(move || {
                PackageIndex::new(&url, None).map(|_| ())
            }));
        }

        let mut errors = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => errors.push(format!("{err:#}")),
                Err(_) => errors.push("thread panicked".to_owned()),
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    #[test]
    fn concurrent_index_opens_do_not_corrupt_the_checkout() {
        let origin = tempfile::tempdir().unwrap();
        let registry_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("test-registries/primary-registry/index");
        fs_err::create_dir_all(origin.path().join("biff")).unwrap();
        fs_err::copy(
            registry_root.join("config.json"),
            origin.path().join("config.json"),
        )
        .unwrap();
        fs_err::copy(
            registry_root.join("biff/minimal"),
            origin.path().join("biff/minimal"),
        )
        .unwrap();
        git_util::init_test_repo(origin.path()).unwrap();

        let url = Url::from_directory_path(origin.path()).unwrap();
        let checkout = index_path(&url).unwrap();
        let _cleanup = RemoveIndex {
            checkout: checkout.clone(),
        };

        // Cold cache: every thread misses `Repository::open` and would otherwise
        // delete the checkout out from under the others. Warm cache: every thread
        // fetches into the checkout that the first wave just created.
        open_concurrently(&url, 6).expect("cold cache");
        open_concurrently(&url, 6).expect("warm cache");

        let lock_path = git_util::index_lock_path(&checkout);
        assert!(checkout.join(".git").is_dir());
        assert!(lock_path.is_file());
        assert_eq!(lock_path.parent(), checkout.parent());
        assert!(!lock_path.starts_with(&checkout));

        let index = PackageIndex::new(&url, None).unwrap();
        let name = PackageName::new("biff", "minimal").unwrap();
        let metadata = index.get_package_metadata(&name).unwrap();
        assert_eq!(metadata.versions.len(), 1);
        assert_eq!(index.config().unwrap().api.host_str(), Some("localhost"));
    }
}
