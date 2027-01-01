use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use anyhow::{Context, Result, bail};
use keyring_core::{CredentialStore as NativeCredentialStore, Entry, Error as KeyringError};
use sha2::{Digest, Sha256};

const KEYRING_SERVICE: &str = "com.rustgrid.agent";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialSource {
    Keychain,
    FallbackFile,
    Missing,
}

impl CredentialSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Keychain => "os_keychain",
            Self::FallbackFile => "private_file_fallback",
            Self::Missing => "missing",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CredentialStore {
    account: String,
    fallback_path: PathBuf,
    force_fallback: bool,
}

impl CredentialStore {
    /// The worker credential that `login` stores.
    pub fn new(instance_api_url: &str, installation_id: &str) -> Result<Self> {
        Self::for_account(account_name("worker", instance_api_url, installation_id))
    }

    /// A person's own RustGrid API key, stored by `api-key set` and used by
    /// `rustgrid-agent api` so it never has to be pasted into a session.
    pub fn personal(instance_api_url: &str, installation_id: &str) -> Result<Self> {
        Self::for_account(account_name("personal", instance_api_url, installation_id))
    }

    fn for_account(account: String) -> Result<Self> {
        let fallback_path = credentials_directory()?.join(format!("{account}.token"));
        Ok(Self {
            account,
            fallback_path,
            force_fallback: env::var("RUSTGRID_CREDENTIAL_STORE")
                .is_ok_and(|value| value.eq_ignore_ascii_case("file")),
        })
    }

    pub fn load(&self) -> Result<(Option<String>, CredentialSource)> {
        if !self.force_fallback {
            match self
                .entry()
                .and_then(|entry| entry.get_password().map_err(Into::into))
            {
                Ok(secret) if !secret.trim().is_empty() => {
                    return Ok((Some(secret), CredentialSource::Keychain));
                }
                Ok(_) => bail!("the OS keychain returned an empty RustGrid credential"),
                Err(error) => {
                    if self.fallback_path.exists() {
                        eprintln!(
                            "[warning] OS keychain is unavailable ({error}); using the private-file credential fallback"
                        );
                    }
                }
            }
        }

        match read_private_file(&self.fallback_path)? {
            Some(secret) if !secret.trim().is_empty() => {
                Ok((Some(secret), CredentialSource::FallbackFile))
            }
            Some(_) => bail!("empty credential in {}", self.fallback_path.display()),
            None => Ok((None, CredentialSource::Missing)),
        }
    }

    pub fn save(&self, secret: &str) -> Result<CredentialSource> {
        if secret.trim().is_empty() {
            bail!("refusing to store an empty RustGrid credential");
        }
        if !self.force_fallback {
            match self
                .entry()
                .and_then(|entry| entry.set_password(secret).map_err(Into::into))
            {
                Ok(()) => {
                    remove_fallback_if_present(&self.fallback_path)?;
                    return Ok(CredentialSource::Keychain);
                }
                Err(error) => eprintln!(
                    "[warning] OS keychain is unavailable ({error}); storing the credential in a private owner-only file"
                ),
            }
        }

        write_private_file_atomic(&self.fallback_path, secret.as_bytes())?;
        Ok(CredentialSource::FallbackFile)
    }

    pub fn delete(&self) -> Result<()> {
        if !self.force_fallback {
            let fallback_exists = self.fallback_path.exists();
            match self.entry()?.delete_credential() {
                Ok(()) | Err(KeyringError::NoEntry) => {}
                Err(error) if fallback_exists => eprintln!(
                    "[warning] OS keychain cleanup failed ({error}); removing the active private-file fallback"
                ),
                Err(error) => {
                    return Err(error)
                        .context("could not remove the RustGrid credential from the OS keychain");
                }
            }
        }
        remove_fallback_if_present(&self.fallback_path)
    }

    pub fn fallback_path(&self) -> &Path {
        &self.fallback_path
    }

    fn entry(&self) -> Result<Entry> {
        native_entry(KEYRING_SERVICE, &self.account).context("could not initialize the OS keychain")
    }
}

// Match the old keyring v1 facade's one-time native store initialization.
// This must never select a mock/in-memory credential store or alter the
// service/account identifiers used to read existing credentials.
static NATIVE_STORE: LazyLock<keyring_core::Result<Arc<NativeCredentialStore>>> =
    LazyLock::new(init_native_store);

fn native_entry(service: &str, account: &str) -> keyring_core::Result<Entry> {
    entry_from_store(&NATIVE_STORE, service, account)
}

fn entry_from_store(
    store: &keyring_core::Result<Arc<NativeCredentialStore>>,
    service: &str,
    account: &str,
) -> keyring_core::Result<Entry> {
    // Entry::new in the former facade called this same builder with no
    // modifiers. Holding our platform default directly avoids changing any
    // process-global default (including those of other consumers).
    store
        .as_ref()
        .map_err(|_| KeyringError::NoDefaultStore)?
        .build(service, account, None)
}

fn init_native_store() -> keyring_core::Result<Arc<NativeCredentialStore>> {
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(target_os = "windows")]
    let store = windows_native_keyring_store::Store::new()?;
    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "ios", target_os = "android"))
    ))]
    let store = zbus_secret_service_keyring_store::Store::new()?;
    #[cfg(all(any(unix, windows), not(any(target_os = "ios", target_os = "android"))))]
    {
        Ok(store)
    }
    #[cfg(not(all(any(unix, windows), not(any(target_os = "ios", target_os = "android")))))]
    Err(KeyringError::Invalid(
        "platform".to_owned(),
        "OS credential store is unsupported on this platform".to_owned(),
    ))
}

fn account_name(kind: &str, instance_api_url: &str, installation_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(instance_api_url.trim_end_matches('/').as_bytes());
    hasher.update(b"\0");
    hasher.update(installation_id.as_bytes());
    format!("{kind}-{}", hex::encode(hasher.finalize()))
}

fn credentials_directory() -> Result<PathBuf> {
    if let Some(path) = env::var_os("RUSTGRID_CREDENTIALS_DIR") {
        return Ok(PathBuf::from(path));
    }
    #[cfg(target_os = "windows")]
    if let Some(path) = env::var_os("APPDATA") {
        return Ok(PathBuf::from(path)
            .join("RustGrid")
            .join("Agent")
            .join("credentials"));
    }
    #[cfg(target_os = "macos")]
    if let Some(path) = env::var_os("HOME") {
        return Ok(PathBuf::from(path)
            .join("Library")
            .join("Application Support")
            .join("RustGrid Agent")
            .join("credentials"));
    }
    if let Some(path) = env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(path)
            .join("rustgrid-agent")
            .join("credentials"));
    }
    if let Some(path) = env::var_os("HOME") {
        return Ok(PathBuf::from(path)
            .join(".config")
            .join("rustgrid-agent")
            .join("credentials"));
    }
    bail!("cannot locate a user credential directory; set RUSTGRID_CREDENTIALS_DIR")
}

pub(crate) fn read_private_file(path: &Path) -> Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect {}", path.display()));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "credential fallback path is not a regular file: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "credential fallback permissions are too broad: {}",
                path.display()
            );
        }
    }
    fs::read_to_string(path)
        .map(Some)
        .with_context(|| format!("could not read {}", path.display()))
}

pub(crate) fn write_private_file_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().context("credential path has no parent")?;
    create_private_directory(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        bail!(
            "refusing to replace non-regular credential path {}",
            path.display()
        );
    }
    let temporary = parent.join(format!(".credential-{}.tmp", uuid::Uuid::new_v4()));
    write_private_file(&temporary, contents)?;
    fs::rename(&temporary, path)
        .with_context(|| format!("could not save credential to {}", path.display()))?;
    Ok(())
}

fn create_private_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("could not create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(unix)]
fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

fn remove_fallback_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not delete {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_names_do_not_expose_instance_or_installation() {
        let account = account_name(
            "worker",
            "https://app.rustgrid.com/api/v1",
            "00000000-0000-4000-8000-000000000001",
        );
        assert!(account.starts_with("worker-"));
        assert!(!account.contains("rustgrid.com"));
        assert!(!account.contains("00000000"));
    }

    #[test]
    fn native_entry_keeps_the_existing_service_and_account_and_crud_contract() {
        // No real native store or process-global default is opened. Use an
        // isolated in-memory test store with synthetic data only.
        let store: keyring_core::Result<Arc<NativeCredentialStore>> =
            Ok(keyring_core::mock::Store::new().unwrap());
        let account = account_name("personal", "https://example.invalid/api/v1", "fixture");
        let entry = entry_from_store(&store, KEYRING_SERVICE, &account).unwrap();
        let mock = entry
            .as_any()
            .downcast_ref::<keyring_core::mock::Cred>()
            .unwrap();
        assert_eq!(mock.specifiers.0, "com.rustgrid.agent");
        assert_eq!(mock.specifiers.1, account);
        assert!(matches!(entry.get_password(), Err(KeyringError::NoEntry)));
        entry.set_password("synthetic-credential-fixture").unwrap();
        assert_eq!(
            entry.get_password().unwrap(),
            "synthetic-credential-fixture"
        );
        entry.delete_credential().unwrap();
        assert!(matches!(entry.get_password(), Err(KeyringError::NoEntry)));
    }

    #[test]
    fn native_store_initialization_failure_remains_no_default_store() {
        let store: keyring_core::Result<Arc<NativeCredentialStore>> = Err(KeyringError::Invalid(
            "fixture".into(),
            "synthetic initialization error".into(),
        ));
        assert!(matches!(
            entry_from_store(&store, KEYRING_SERVICE, "synthetic-account"),
            Err(KeyringError::NoDefaultStore)
        ));
    }

    #[test]
    fn personal_keys_never_share_the_worker_credential_slot() {
        let worker = account_name("worker", "https://app.rustgrid.com/api/v1", "id");
        let personal = account_name("personal", "https://app.rustgrid.com/api/v1", "id");
        assert!(personal.starts_with("personal-"));
        assert_ne!(worker, personal);
    }
}
