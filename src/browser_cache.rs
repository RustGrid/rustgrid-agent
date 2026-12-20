//! Worker-owned cache of Playwright browsers for Docker Sandboxes.
//!
//! A sandbox downloads its browsers into its own filesystem, so every new
//! sandbox used to download them again. This cache keeps one verified copy
//! per compatible environment on the worker and mounts it read-only into
//! later sandboxes.
//!
//! Layout under the cache root:
//!
//! - `ready/<key>/manifest.json` and `ready/<key>/browsers/`: a complete
//!   entry. It only ever appears by renaming a finished, verified staging
//!   directory, so a half-populated entry is never visible as ready, and it
//!   is never written again.
//! - `staging/<key>.<run>.<pid>/`: one run's copy while it is checked.
//!
//! Only browser files are stored: no source tree and no credentials.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: u8 = 1;
const MANIFEST: &str = "manifest.json";
const BROWSERS: &str = "browsers";
/// Playwright writes this file into a browser directory last.
const INSTALLATION_COMPLETE: &str = "INSTALLATION_COMPLETE";
/// The browser directories `playwright install chromium` must have produced.
const REQUIRED_BROWSERS: [&str; 1] = ["chromium"];

/// What makes two sandboxes able to share one copy of the browsers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CacheKey {
    /// The Playwright version the repository locks, which pins the browser
    /// revisions.
    pub playwright: String,
    /// The sandbox's operating system family and CPU architecture.
    pub os: String,
    pub arch: String,
    /// The sandbox template the worker creates sandboxes from.
    pub image: String,
    /// Who may share the entry: the repository. Its own install scripts run
    /// in the sandbox before the browsers are copied out, so an entry is
    /// never handed to another repository's sandboxes.
    pub scope: String,
}

impl CacheKey {
    /// The entry's directory name. Readable where the parts are safe to put
    /// in a path, with a digest over all of them so that no two keys share
    /// a name.
    pub(crate) fn id(&self) -> String {
        let mut digest = Sha256::new();
        for part in [
            &self.playwright,
            &self.os,
            &self.arch,
            &self.image,
            &self.scope,
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        let digest = hex::encode(digest.finalize());
        format!(
            "pw-{}-{}-{}-{}",
            path_safe(&self.playwright),
            path_safe(&self.os),
            path_safe(&self.arch),
            &digest[..24]
        )
    }
}

fn path_safe(part: &str) -> String {
    part.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(48)
        .collect::<String>()
        // No run of dots: nothing in a name can read as a parent directory.
        .replace("..", "__")
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Manifest {
    pub schema_version: u8,
    pub key: CacheKey,
    /// What the sandbox that produced the entry reported about itself
    /// (`ID VERSION_ID machine`). A sandbox that reports anything else does
    /// not use the entry, even under the same template name.
    pub sandbox_identity: String,
    /// The browser directories in the entry.
    pub browsers: Vec<String>,
}

/// Why an entry is not used. Each is reported with the fallback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Miss {
    /// No entry exists for the key.
    Absent,
    /// The entry's manifest is missing, unreadable or not valid.
    ManifestUnreadable,
    /// The manifest names another key or schema than the one asked for.
    ManifestMismatch,
    /// A browser the manifest lists is missing or was not fully installed.
    Incomplete,
}

impl Miss {
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::ManifestUnreadable => "manifest_unreadable",
            Self::ManifestMismatch => "manifest_mismatch",
            Self::Incomplete => "incomplete",
        }
    }
}

/// A complete entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Entry {
    /// The directory to mount read-only into a sandbox.
    pub mount: PathBuf,
    /// `PLAYWRIGHT_BROWSERS_PATH` inside it.
    pub browsers: PathBuf,
    pub manifest: Manifest,
}

/// Why a staged copy was not stored. Nothing is stored in any of these cases.
#[derive(Debug)]
pub(crate) enum NotStored {
    /// The copy is not what a complete install looks like.
    Rejected(String),
    /// The worker could not write the entry.
    Io(io::Error),
}

impl std::fmt::Display for NotStored {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(reason) => write!(formatter, "the copy was rejected: {reason}"),
            Self::Io(error) => write!(
                formatter,
                "the worker could not write the entry: {}",
                error.kind()
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stored {
    /// This copy became the entry.
    Stored,
    /// Another run stored the entry first; this copy was discarded.
    AlreadyPresent,
}

#[derive(Clone, Debug)]
pub(crate) struct BrowserCache {
    root: PathBuf,
}

impl BrowserCache {
    pub(crate) fn new(workspace_root: &Path) -> Self {
        Self {
            root: workspace_root.join(".cache").join("playwright-sandbox"),
        }
    }

    #[cfg(test)]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    fn entry_path(&self, key: &CacheKey) -> PathBuf {
        self.root.join("ready").join(key.id())
    }

    /// The complete entry for `key`, or why there is none to use. An entry
    /// counts only if its manifest names exactly this key and every browser
    /// it lists is there with Playwright's completion marker.
    pub(crate) fn lookup(&self, key: &CacheKey) -> Result<Entry, Miss> {
        let mount = self.entry_path(key);
        if !mount.is_dir() {
            return Err(Miss::Absent);
        }
        let manifest: Manifest = fs::read(mount.join(MANIFEST))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or(Miss::ManifestUnreadable)?;
        if manifest.schema_version != SCHEMA_VERSION || manifest.key != *key {
            return Err(Miss::ManifestMismatch);
        }
        let browsers = mount.join(BROWSERS);
        let listed_complete = !manifest.browsers.is_empty()
            && manifest.browsers.iter().all(|name| {
                is_plain_name(name) && browsers.join(name).join(INSTALLATION_COMPLETE).is_file()
            });
        if !listed_complete || !has_required_browsers(&manifest.browsers) {
            return Err(Miss::Incomplete);
        }
        Ok(Entry {
            mount,
            browsers,
            manifest,
        })
    }

    /// A new, empty directory for one run's copy. The browsers are copied to
    /// [`Self::staged_browsers`] inside it.
    pub(crate) fn stage(&self, key: &CacheKey, run_id: &str) -> io::Result<PathBuf> {
        let staging = self.root.join("staging").join(format!(
            "{}.{}.{}",
            key.id(),
            path_safe(run_id),
            std::process::id()
        ));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        fs::create_dir_all(&staging)?;
        Ok(staging)
    }

    pub(crate) fn staged_browsers(staging: &Path) -> PathBuf {
        staging.join(BROWSERS)
    }

    /// Checks the staged copy and, only if it is a complete install, makes it
    /// the entry for `key` in one rename. If another run's entry is already
    /// there, that one stays and this copy is discarded. The staging
    /// directory is gone afterwards in every case.
    pub(crate) fn store(
        &self,
        key: &CacheKey,
        staging: &Path,
        sandbox_identity: &str,
    ) -> Result<Stored, NotStored> {
        let result = self.store_checked(key, staging, sandbox_identity);
        if staging.exists() {
            let _ = fs::remove_dir_all(staging);
        }
        result
    }

    fn store_checked(
        &self,
        key: &CacheKey,
        staging: &Path,
        sandbox_identity: &str,
    ) -> Result<Stored, NotStored> {
        let browsers = Self::staged_browsers(staging);
        flatten_copied_directory(&browsers).map_err(NotStored::Io)?;
        let names = verified_browsers(&browsers)?;
        let manifest = Manifest {
            schema_version: SCHEMA_VERSION,
            key: key.clone(),
            sandbox_identity: sandbox_identity.to_owned(),
            browsers: names,
        };
        let bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| NotStored::Io(io::Error::other(error)))?;
        fs::write(staging.join(MANIFEST), bytes).map_err(NotStored::Io)?;
        fs::File::open(staging.join(MANIFEST))
            .and_then(|file| file.sync_all())
            .map_err(NotStored::Io)?;
        let entry = self.entry_path(key);
        let parent = entry.parent().expect("an entry has a parent");
        fs::create_dir_all(parent).map_err(NotStored::Io)?;
        match fs::rename(staging, &entry) {
            Ok(()) => Ok(Stored::Stored),
            // A directory is never renamed over a non-empty one: the entry
            // another run stored first stays as it is.
            Err(_) if entry.is_dir() => Ok(Stored::AlreadyPresent),
            Err(error) => Err(NotStored::Io(error)),
        }
    }
}

fn is_plain_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn has_required_browsers(names: &[String]) -> bool {
    REQUIRED_BROWSERS.iter().all(|required| {
        names
            .iter()
            .any(|name| name.strip_prefix(required).is_some_and(is_revision_suffix))
    })
}

/// `-1234`, as in `chromium-1234`.
fn is_revision_suffix(suffix: &str) -> bool {
    suffix.strip_prefix('-').is_some_and(|revision| {
        !revision.is_empty() && revision.bytes().all(|b| b.is_ascii_digit())
    })
}

/// `sbx cp` places the copied directory itself at the destination, so the
/// browsers may arrive one level down. Moves them up when they do.
fn flatten_copied_directory(browsers: &Path) -> io::Result<()> {
    let nested = browsers.join("ms-playwright");
    if !nested.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&nested)? {
        let entry = entry?;
        fs::rename(entry.path(), browsers.join(entry.file_name()))?;
    }
    fs::remove_dir(&nested)
}

/// The browser directories of a staged copy, if it is a complete install
/// that is safe to hand to another sandbox: every browser directory carries
/// Playwright's completion marker, Chromium is among them, and nothing in the
/// tree is a symbolic link that leaves it or a file that is not a regular
/// file or directory.
fn verified_browsers(browsers: &Path) -> Result<Vec<String>, NotStored> {
    let reject = |reason: &str| NotStored::Rejected(reason.to_owned());
    if !browsers.is_dir() {
        return Err(reject("no browser directory was copied"));
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(browsers).map_err(NotStored::Io)? {
        let entry = entry.map_err(NotStored::Io)?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(reject("a browser directory has a name that is not UTF-8"));
        };
        let kind = entry.file_type().map_err(NotStored::Io)?;
        // Playwright's own bookkeeping; it is rebuilt per installation.
        if name == ".links" {
            fs::remove_dir_all(entry.path()).map_err(NotStored::Io)?;
            continue;
        }
        if !kind.is_dir() {
            return Err(reject(
                "the copy holds something other than browser directories",
            ));
        }
        if !entry.path().join(INSTALLATION_COMPLETE).is_file() {
            return Err(reject("a browser was not fully installed"));
        }
        check_tree(&entry.path())?;
        names.push(name);
    }
    names.sort();
    if !has_required_browsers(&names) {
        return Err(reject("Chromium is not in the copy"));
    }
    Ok(names)
}

fn check_tree(directory: &Path) -> Result<(), NotStored> {
    for entry in fs::read_dir(directory).map_err(NotStored::Io)? {
        let entry = entry.map_err(NotStored::Io)?;
        let kind = entry.file_type().map_err(NotStored::Io)?;
        if kind.is_dir() {
            check_tree(&entry.path())?;
        } else if kind.is_symlink() {
            let target = fs::read_link(entry.path()).map_err(NotStored::Io)?;
            let stays_inside = target
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
            if !stays_inside {
                return Err(NotStored::Rejected(
                    "a symbolic link in the copy points outside it".to_owned(),
                ));
            }
        } else if !kind.is_file() {
            return Err(NotStored::Rejected(
                "the copy holds a device, socket or pipe".to_owned(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn key(playwright: &str) -> CacheKey {
        CacheKey {
            playwright: playwright.to_owned(),
            os: "linux".to_owned(),
            arch: "aarch64".to_owned(),
            image: "docker/sandbox-templates:codex@sha256:aaaa".to_owned(),
            scope: "RustGrid/rustgrid".to_owned(),
        }
    }

    /// Writes what a complete `playwright install chromium` leaves behind.
    pub(crate) fn install_into(browsers: &Path) {
        for name in [
            "chromium-1228",
            "chromium_headless_shell-1228",
            "ffmpeg-1011",
        ] {
            let directory = browsers.join(name);
            fs::create_dir_all(directory.join("chrome-linux")).unwrap();
            fs::write(directory.join("chrome-linux").join("chrome"), name).unwrap();
            fs::write(directory.join(INSTALLATION_COMPLETE), "").unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{install_into, key};
    use super::*;

    const IDENTITY: &str = "ubuntu 26.04 aarch64";

    fn cache() -> (BrowserCache, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        (BrowserCache::new(directory.path()), directory)
    }

    fn staged(cache: &BrowserCache, key: &CacheKey, run: &str) -> PathBuf {
        let staging = cache.stage(key, run).unwrap();
        install_into(&BrowserCache::staged_browsers(&staging));
        staging
    }

    #[test]
    fn a_stored_copy_is_found_under_its_exact_key_only() {
        let (cache, _directory) = cache();
        let key = key("1.56.1");
        assert_eq!(cache.lookup(&key), Err(Miss::Absent));

        let staging = staged(&cache, &key, "run-1");
        assert_eq!(
            cache.store(&key, &staging, IDENTITY).unwrap(),
            Stored::Stored
        );

        let entry = cache.lookup(&key).unwrap();
        assert_eq!(entry.browsers, entry.mount.join("browsers"));
        assert_eq!(entry.manifest.sandbox_identity, IDENTITY);
        assert_eq!(
            entry.manifest.browsers,
            [
                "chromium-1228",
                "chromium_headless_shell-1228",
                "ffmpeg-1011"
            ]
        );
        assert!(
            entry
                .browsers
                .join("chromium-1228/chrome-linux/chrome")
                .is_file()
        );
        assert!(!staging.exists());

        // Every part of the key separates entries.
        for other in [
            CacheKey {
                playwright: "1.57.0".into(),
                ..key.clone()
            },
            CacheKey {
                os: "darwin".into(),
                ..key.clone()
            },
            CacheKey {
                arch: "x86_64".into(),
                ..key.clone()
            },
            CacheKey {
                image: "docker/sandbox-templates:codex@sha256:bbbb".into(),
                ..key.clone()
            },
            CacheKey {
                scope: "RustGrid/rustgrid-agent".into(),
                ..key.clone()
            },
        ] {
            assert_ne!(other.id(), key.id());
            assert_eq!(cache.lookup(&other), Err(Miss::Absent), "{other:?}");
        }
    }

    #[test]
    fn key_parts_that_only_differ_in_where_they_are_split_do_not_collide() {
        let one = CacheKey {
            image: "ab".into(),
            scope: "c".into(),
            ..key("1.56.1")
        };
        let other = CacheKey {
            image: "a".into(),
            scope: "bc".into(),
            ..key("1.56.1")
        };
        assert_ne!(one.id(), other.id());
        // Nothing of an unsafe part reaches the path.
        let odd = CacheKey {
            playwright: "../../x".into(),
            ..key("1")
        };
        assert!(
            !odd.id().contains('/') && !odd.id().contains(".."),
            "{}",
            odd.id()
        );
    }

    #[test]
    fn an_unfinished_or_foreign_copy_is_rejected_and_nothing_becomes_visible() {
        let (cache, _directory) = cache();
        let key = key("1.56.1");
        let browsers = |staging: &Path| BrowserCache::staged_browsers(staging);

        // Nothing was copied.
        let staging = cache.stage(&key, "run-1").unwrap();
        assert!(matches!(
            cache.store(&key, &staging, IDENTITY),
            Err(NotStored::Rejected(_))
        ));

        // A browser without the completion marker: a download cut short.
        let staging = staged(&cache, &key, "run-1");
        fs::remove_file(
            browsers(&staging)
                .join("chromium-1228")
                .join(INSTALLATION_COMPLETE),
        )
        .unwrap();
        assert!(matches!(
            cache.store(&key, &staging, IDENTITY),
            Err(NotStored::Rejected(_))
        ));

        // Complete directories, but no Chromium among them.
        let staging = staged(&cache, &key, "run-1");
        fs::remove_dir_all(browsers(&staging).join("chromium-1228")).unwrap();
        assert!(matches!(
            cache.store(&key, &staging, IDENTITY),
            Err(NotStored::Rejected(_))
        ));

        // A stray file beside the browsers.
        let staging = staged(&cache, &key, "run-1");
        fs::write(browsers(&staging).join("id_rsa"), "x").unwrap();
        assert!(matches!(
            cache.store(&key, &staging, IDENTITY),
            Err(NotStored::Rejected(_))
        ));

        assert_eq!(cache.lookup(&key), Err(Miss::Absent));
        assert!(!cache.root().join("ready").join(key.id()).exists());
        assert_eq!(
            fs::read_dir(cache.root().join("staging")).unwrap().count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_that_leaves_the_copy_is_rejected() {
        let (cache, directory) = cache();
        let key = key("1.56.1");
        let secret = directory.path().join("secret");
        fs::write(&secret, "x").unwrap();
        for target in [secret.clone(), PathBuf::from("../../../secret")] {
            let staging = staged(&cache, &key, "run-1");
            std::os::unix::fs::symlink(
                &target,
                BrowserCache::staged_browsers(&staging).join("chromium-1228/chrome-linux/link"),
            )
            .unwrap();
            assert!(
                matches!(
                    cache.store(&key, &staging, IDENTITY),
                    Err(NotStored::Rejected(_))
                ),
                "{target:?}"
            );
        }
        // A link that stays inside the browser directory is part of it.
        let staging = staged(&cache, &key, "run-1");
        std::os::unix::fs::symlink(
            "chrome",
            BrowserCache::staged_browsers(&staging).join("chromium-1228/chrome-linux/alias"),
        )
        .unwrap();
        assert_eq!(
            cache.store(&key, &staging, IDENTITY).unwrap(),
            Stored::Stored
        );
    }

    #[test]
    fn a_copy_that_arrived_one_directory_down_is_stored_flat() {
        let (cache, _directory) = cache();
        let key = key("1.56.1");
        let staging = cache.stage(&key, "run-1").unwrap();
        install_into(&BrowserCache::staged_browsers(&staging).join("ms-playwright"));
        fs::create_dir_all(BrowserCache::staged_browsers(&staging).join("ms-playwright/.links"))
            .unwrap();

        assert_eq!(
            cache.store(&key, &staging, IDENTITY).unwrap(),
            Stored::Stored
        );

        let entry = cache.lookup(&key).unwrap();
        assert!(
            entry
                .browsers
                .join("chromium-1228")
                .join(INSTALLATION_COMPLETE)
                .is_file()
        );
        assert!(!entry.browsers.join("ms-playwright").exists());
        assert!(!entry.browsers.join(".links").exists());
    }

    #[test]
    fn the_first_of_two_runs_to_finish_keeps_the_entry_and_the_other_is_discarded() {
        let (cache, _directory) = cache();
        let key = key("1.56.1");
        let first = staged(&cache, &key, "run-1");
        let second = staged(&cache, &key, "run-2");
        fs::write(
            BrowserCache::staged_browsers(&second).join("chromium-1228/chrome-linux/chrome"),
            "second",
        )
        .unwrap();

        assert_eq!(cache.store(&key, &first, "first").unwrap(), Stored::Stored);
        assert_eq!(
            cache.store(&key, &second, "second").unwrap(),
            Stored::AlreadyPresent
        );

        let entry = cache.lookup(&key).unwrap();
        assert_eq!(entry.manifest.sandbox_identity, "first");
        assert_eq!(
            fs::read_to_string(entry.browsers.join("chromium-1228/chrome-linux/chrome")).unwrap(),
            "chromium-1228"
        );
        assert!(!first.exists() && !second.exists());
    }

    #[test]
    fn runs_storing_at_the_same_moment_leave_exactly_one_complete_entry() {
        let (cache, _directory) = cache();
        let key = key("1.56.1");
        let stagings: Vec<_> = (0..8)
            .map(|run| staged(&cache, &key, &format!("run-{run}")))
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(stagings.len()));

        let outcomes: Vec<_> = stagings
            .into_iter()
            .map(|staging| {
                let (cache, key, barrier) = (cache.clone(), key.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    cache.store(&key, &staging, IDENTITY).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();

        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == Stored::Stored)
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == Stored::AlreadyPresent)
                .count(),
            7
        );
        cache.lookup(&key).unwrap();
        assert_eq!(
            fs::read_dir(cache.root().join("staging")).unwrap().count(),
            0
        );
    }

    #[test]
    fn an_entry_that_was_damaged_after_it_was_stored_is_not_used() {
        let (cache, _directory) = cache();
        let key = key("1.56.1");
        let store = || {
            let staging = staged(&cache, &key, "run-1");
            cache.store(&key, &staging, IDENTITY).unwrap();
            cache.lookup(&key).unwrap()
        };
        let reset = |entry: &Entry| fs::remove_dir_all(&entry.mount).unwrap();

        let entry = store();
        fs::remove_file(
            entry
                .browsers
                .join("chromium-1228")
                .join(INSTALLATION_COMPLETE),
        )
        .unwrap();
        assert_eq!(cache.lookup(&key), Err(Miss::Incomplete));
        reset(&entry);

        let entry = store();
        fs::write(entry.mount.join(MANIFEST), "{").unwrap();
        assert_eq!(cache.lookup(&key), Err(Miss::ManifestUnreadable));
        reset(&entry);

        let entry = store();
        let mut manifest = entry.manifest.clone();
        manifest.key.scope = "another/repository".into();
        fs::write(
            entry.mount.join(MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert_eq!(cache.lookup(&key), Err(Miss::ManifestMismatch));
        reset(&entry);

        let entry = store();
        let mut manifest = entry.manifest.clone();
        manifest.browsers = vec!["../../outside".into()];
        fs::write(
            entry.mount.join(MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert_eq!(cache.lookup(&key), Err(Miss::Incomplete));
    }
}
