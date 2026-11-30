/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

//! One record per API origin and config directory (a profile): a 0600
//! file in a 0700 directory owned by this user (`~/.videocall/`), or the OS
//! keychain on macOS/Windows with the file as fallback. `config.toml` in
//! the same directory says which ([`KeyStore`]); `auth login` writes it.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const KEYCHAIN_SERVICE: &str = "videocall-cli";

pub const CONFIG_DIR_ENV: &str = "VIDEOCALL_CONFIG_DIR";

/// The config directory's name under the home directory.
pub const DEFAULT_DIR_NAME: &str = ".videocall";

/// The config file's name in the config directory.
pub const CONFIG_FILE: &str = "config.toml";

/// The `version` this binary reads and writes in [`CONFIG_FILE`].
pub const CONFIG_VERSION: i64 = 1;

/// Where device keys are kept: `key_store` in [`CONFIG_FILE`], and
/// `auth login --key-store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum KeyStore {
    /// A 0600 file in ~/.videocall/ (VIDEOCALL_CONFIG_DIR moves it). Never
    /// touches the OS keychain.
    File,
    /// The OS keychain (macOS and Windows only), falling back to the file
    /// if the keychain refuses to save. macOS may ask to allow access.
    Keychain,
}

impl KeyStore {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyStore::File => "file",
            KeyStore::Keychain => "keychain",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "file" => Some(KeyStore::File),
            "keychain" => Some(KeyStore::Keychain),
            _ => None,
        }
    }
}

impl std::fmt::Display for KeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A store failure. Messages never contain the key.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot determine a config directory; set {CONFIG_DIR_ENV}")]
    NoConfigDir,
    /// The string says where keychain mode was asked for.
    #[error(
        "{0} asks for the OS keychain, which videocall-cli supports on macOS and Windows only; \
         use \"file\""
    )]
    NoKeychain(String),
    #[error("{0}: {1}")]
    Config(String, String),
    #[error("refusing to use {0}: {1}")]
    Insecure(String, String),
    #[error("{0} is corrupt; run `videocall-cli auth logout`, then log in again")]
    Corrupt(String),
    #[error("keychain error: {0}")]
    Keychain(String),
    #[error("{0}: {1}")]
    Io(String, io::Error),
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> StoreError + '_ {
    move |e| StoreError::Io(path.display().to_string(), e)
}

/// One registered device, as stored. `Debug` redacts the key.
// Serialize writes the seed in clear: only `Store::save` may serialize this.
#[derive(Debug, Serialize, Deserialize)]
pub struct StoredDevice {
    /// Checked on load, so two origins can never share a key.
    pub origin: String,
    pub device_id: String,
    pub fingerprint: String,
    pub name: String,
    pub user_id: String,
    pub user_name: String,
    /// The 32-byte Ed25519 seed, base64url.
    #[serde(serialize_with = "expose", deserialize_with = "secret")]
    pub private_key: SecretString,
}

fn expose<S: Serializer>(key: &SecretString, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(key.expose_secret())
}

fn secret<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SecretString, D::Error> {
    String::deserialize(deserializer).map(SecretString::from)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Keychain,
    File(PathBuf),
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Location::Keychain => write!(f, "the OS keychain (service \"{KEYCHAIN_SERVICE}\")"),
            Location::File(path) => write!(f, "{}", path.display()),
        }
    }
}

/// Every key stored for one origin, read so it can be revoked before it
/// is deleted or replaced.
#[derive(Debug, Default)]
pub struct StoredKeys {
    /// Readable keys, one per device id.
    pub devices: Vec<(StoredDevice, Location)>,
    /// Keys that exist but cannot be read (corrupt, another user's file, a
    /// keychain error): they are deleted without a revoke.
    pub unreadable: Vec<(Location, StoreError)>,
}

impl StoredKeys {
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty() && self.unreadable.is_empty()
    }
}

/// `VIDEOCALL_CONFIG_DIR` if set and not empty, else `~/.videocall`.
pub(crate) fn config_dir_from(
    env: impl Fn(&str) -> Option<String>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    env(CONFIG_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(DEFAULT_DIR_NAME)))
}

/// Whether the config directory is overridden with `VIDEOCALL_CONFIG_DIR`
/// (an empty value counts as unset, as in [`config_dir_from`]).
///
/// A config directory is a profile. The default directory's keychain item
/// is keyed by the server origin alone. An overridden directory in
/// keychain mode gets its own item ([`profile_account`]), so it can never
/// read, overwrite, revoke or delete the default profile's key. This
/// checks the variable, not the path: an override that points at the
/// default directory still counts as overridden, and is a profile of its
/// own.
pub(crate) fn config_dir_overridden(env: impl Fn(&str) -> Option<String>) -> bool {
    env(CONFIG_DIR_ENV).is_some_and(|v| !v.is_empty())
}

/// The keychain account of `origin` in the profile at `profile` (an
/// absolute path): `<origin>#<profile>`, for example
/// `https://api.example.com#/home/u/work-profile`. An origin never holds a
/// `#`, so the first one splits the two, and the default profile's account
/// (the bare origin) has none. The path is made absolute without resolving
/// symlinks (`std::path::absolute`), so it is the same before and after
/// the directory exists; two spellings of one directory (through a symlink,
/// or with `..`) are two profiles. A path that is not UTF-8 is written
/// lossily.
pub(crate) fn profile_account(origin: &str, profile: &str) -> String {
    format!("{origin}#{profile}")
}

/// The key file's name for `origin`, one-to-one: letters, digits, `.` and
/// `-` stay, `://` becomes `_`, and every other byte is `%XX`. The default
/// server's file is `https_api.videocall.rs.toml`.
pub(crate) fn file_name(origin: &str) -> String {
    let mut name = String::with_capacity(origin.len() + 5);
    let mut rest = origin;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("://") {
            name.push('_');
            rest = after;
            continue;
        }
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
            name.push(c);
        } else {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                let _ = write!(name, "%{byte:02X}");
            }
        }
        rest = &rest[c.len_utf8()..];
    }
    name.push_str(".toml");
    name
}

/// What [`CONFIG_FILE`] holds. Every field is optional here so a missing
/// one gets an error that names it.
#[derive(Deserialize)]
struct RawConfig {
    version: Option<i64>,
    key_store: Option<String>,
}

/// A config directory (a profile): its key files and [`CONFIG_FILE`].
#[derive(Debug, Clone)]
pub struct ConfigDir {
    dir: PathBuf,
    /// The absolute directory when it is overridden; see [`Store`].
    profile: Option<String>,
}

impl ConfigDir {
    /// `VIDEOCALL_CONFIG_DIR`, else `~/.videocall`.
    pub fn locate() -> Result<Self, StoreError> {
        #[allow(deprecated)] // `home_dir` is correct on every platform we ship.
        let home = std::env::home_dir();
        Self::from_env(crate::constants::env_lookup, home)
    }

    pub(crate) fn from_env(
        env: impl Fn(&str) -> Option<String>,
        home: Option<PathBuf>,
    ) -> Result<Self, StoreError> {
        let dir = config_dir_from(&env, home).ok_or(StoreError::NoConfigDir)?;
        let profile = if config_dir_overridden(&env) {
            let absolute = std::path::absolute(&dir).map_err(io_err(&dir))?;
            Some(absolute.to_string_lossy().into_owned())
        } else {
            None
        };
        Ok(Self { dir, profile })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    /// The `key_store` in [`CONFIG_FILE`], `None` if there is no file.
    pub fn read_key_store(&self) -> Result<Option<KeyStore>, StoreError> {
        let path = self.config_path();
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err(&path)(e)),
            Ok(text) => text,
        };
        let bad = |why: String| StoreError::Config(path.display().to_string(), why);
        let raw: RawConfig = toml::from_str(&text).map_err(|e| bad(e.message().to_string()))?;
        match raw.version {
            Some(CONFIG_VERSION) => {}
            Some(version) => {
                return Err(bad(format!(
                    "version {version} is not one this videocall-cli knows (it reads version \
                     {CONFIG_VERSION}); upgrade videocall-cli or fix the file"
                )))
            }
            None => return Err(bad(format!("missing `version = {CONFIG_VERSION}`"))),
        }
        let key_store = raw
            .key_store
            .ok_or_else(|| bad("missing key_store".into()))?;
        KeyStore::parse(&key_store).map(Some).ok_or_else(|| {
            bad(format!(
                "key_store must be \"file\" or \"keychain\", got {key_store:?}"
            ))
        })
    }

    /// Writes [`CONFIG_FILE`] atomically, 0600 on Unix.
    pub fn write_key_store(&self, kind: KeyStore) -> Result<PathBuf, StoreError> {
        ensure_private_dir(&self.dir)?;
        let path = self.config_path();
        let text = format!("version = {CONFIG_VERSION}\nkey_store = \"{kind}\"\n");
        write_private(&path, text.as_bytes())?;
        Ok(path)
    }

    /// The store [`CONFIG_FILE`] selects, the file store without one.
    /// `keychain` is used only in keychain mode.
    pub fn open(&self, keychain: Option<Arc<dyn Keychain>>) -> Result<Store, StoreError> {
        match self.read_key_store()? {
            Some(kind) => {
                let source = format!("key_store = \"{kind}\" in {}", self.config_path().display());
                self.store(kind, true, &source, keychain)
            }
            None => self.store(KeyStore::File, false, "", None),
        }
    }

    /// The `kind` store in this directory. File mode drops `keychain`;
    /// keychain mode without one is [`StoreError::NoKeychain`], naming
    /// `source`. `configured` says whether [`CONFIG_FILE`] chose `kind`.
    pub fn store(
        &self,
        kind: KeyStore,
        configured: bool,
        source: &str,
        keychain: Option<Arc<dyn Keychain>>,
    ) -> Result<Store, StoreError> {
        let keychain = match kind {
            KeyStore::File => None,
            KeyStore::Keychain => {
                Some(keychain.ok_or_else(|| StoreError::NoKeychain(source.into()))?)
            }
        };
        Ok(Store {
            dir: self.dir.clone(),
            keychain,
            profile: self.profile.clone(),
            configured,
        })
    }
}

/// The OS keychain, behind a seam so tests can stand in for it. Any call
/// may block (macOS asks the user about an unsigned build). `account` is
/// the item's account name: the origin, or [`profile_account`].
pub trait Keychain: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<String>, StoreError>;
    fn set(&self, account: &str, value: &str) -> Result<(), StoreError>;
    fn delete(&self, account: &str) -> Result<(), StoreError>;
}

/// The platform keychain (macOS, Windows).
struct OsKeychain;

impl Keychain for OsKeychain {
    fn get(&self, account: &str) -> Result<Option<String>, StoreError> {
        keychain::get(account)
    }

    fn set(&self, account: &str, value: &str) -> Result<(), StoreError> {
        keychain::set(account, value)
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        keychain::delete(account)
    }
}

/// The platform keychain, `None` where there is none (Linux). Making it
/// calls nothing.
pub fn os_keychain() -> Option<Arc<dyn Keychain>> {
    keychain::AVAILABLE.then(|| Arc::new(OsKeychain) as Arc<dyn Keychain>)
}

/// Where device keys live. A file-mode store holds no keychain at all, so
/// it cannot call one.
#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
    /// `Some` only in keychain mode.
    keychain: Option<Arc<dyn Keychain>>,
    /// The absolute config directory when it is overridden: keychain
    /// items are then [`profile_account`]s. `None` for the default
    /// profile, whose accounts are bare origins.
    profile: Option<String>,
    /// [`CONFIG_FILE`] chose this store (else it is the default).
    configured: bool,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("dir", &self.dir)
            .field("keychain", &self.keychain.is_some())
            .field("profile", &self.profile)
            .field("configured", &self.configured)
            .finish()
    }
}

impl Store {
    /// The store the config file selects ([`ConfigDir::open`]) in the
    /// default or overridden config directory.
    pub fn open_configured() -> Result<Self, StoreError> {
        ConfigDir::locate()?.open(os_keychain())
    }

    /// A file-mode store in `dir`.
    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            keychain: None,
            profile: None,
            configured: false,
        }
    }

    /// A keychain-mode store over `keychain`, with `dir` as file fallback.
    pub fn with_keychain(dir: PathBuf, keychain: Arc<dyn Keychain>) -> Self {
        Self {
            dir,
            keychain: Some(keychain),
            profile: None,
            configured: false,
        }
    }

    pub fn kind(&self) -> KeyStore {
        match self.keychain {
            None => KeyStore::File,
            Some(_) => KeyStore::Keychain,
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    /// Which store is in use and why, for `auth status`.
    pub fn describe_kind(&self) -> String {
        let config = self.config_path();
        match self.configured {
            true => format!("{} (set in {})", self.kind(), config.display()),
            false => format!(
                "{} (the default; {} does not exist)",
                self.kind(),
                config.display()
            ),
        }
    }

    /// The keychain account for `origin` in this store's profile.
    fn account(&self, origin: &str) -> String {
        match &self.profile {
            None => origin.to_owned(),
            Some(profile) => profile_account(origin, profile),
        }
    }

    pub fn path(&self, origin: &str) -> PathBuf {
        self.dir.join(file_name(origin))
    }

    /// Where a key for `origin` is looked for, for messages.
    pub fn describe(&self, origin: &str) -> String {
        let file = self.path(origin).display().to_string();
        match self.keychain {
            None => file,
            Some(_) => format!("{} or {file}", Location::Keychain),
        }
    }

    /// The file comes first: in keychain mode it exists only if the
    /// keychain refused the last save or the key was saved in file mode,
    /// and either way it is the one in use.
    pub fn load(&self, origin: &str) -> Result<Option<(StoredDevice, Location)>, StoreError> {
        let path = self.path(origin);
        if let Some(text) = read_file(&path, true)? {
            let source = path.display().to_string();
            if let Some(device) = parse(&text, origin, &source)? {
                return Ok(Some((device, Location::File(path))));
            }
        }
        let Some(keychain) = self.keychain.as_deref() else {
            return Ok(None);
        };
        match keychain.get(&self.account(origin)) {
            Ok(Some(text)) => {
                let text = Zeroizing::new(text);
                Ok(parse(&text, origin, "keychain item")?.map(|d| (d, Location::Keychain)))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::warn!("{e}; no key file either");
                Ok(None)
            }
        }
    }

    /// Every key for `origin` this store holds, to revoke before deleting
    /// or replacing them: the file, read even when other users can access
    /// it (it must still be this user's), and in keychain mode the
    /// keychain item.
    pub fn stored_keys(&self, origin: &str) -> StoredKeys {
        let mut found = StoredKeys::default();
        let mut add =
            |result: Result<Option<StoredDevice>, StoreError>, location: Location| match result {
                Ok(Some(device)) => {
                    if !found
                        .devices
                        .iter()
                        .any(|(d, _)| d.device_id == device.device_id)
                    {
                        found.devices.push((device, location));
                    }
                }
                Ok(None) => {}
                Err(e) => found.unreadable.push((location, e)),
            };
        let path = self.path(origin);
        let source = path.display().to_string();
        let file = read_file(&path, false)
            .and_then(|text| text.map_or(Ok(None), |text| parse(&text, origin, &source)));
        add(file, Location::File(path));
        if let Some(keychain) = self.keychain.as_deref() {
            let item = keychain
                .get(&self.account(origin))
                .and_then(|text| match text {
                    Some(text) => parse(&Zeroizing::new(text), origin, "keychain item"),
                    None => Ok(None),
                });
            add(item, Location::Keychain);
        }
        found
    }

    pub fn save(&self, device: &StoredDevice) -> Result<Location, StoreError> {
        let origin = device.origin.as_str();
        let text = Zeroizing::new(toml::to_string(device).map_err(|e| {
            StoreError::Io("encoding the device record".into(), io::Error::other(e))
        })?);
        if let Some(keychain) = self.keychain.as_deref() {
            match keychain.set(&self.account(origin), &text) {
                Ok(()) => return self.remove_file(origin).map(|()| Location::Keychain),
                Err(e) => tracing::warn!("{e}; storing the key in a file instead"),
            }
        }
        ensure_private_dir(&self.dir)?;
        let path = self.path(origin);
        write_private(&path, text.as_bytes())?;
        if let Some(keychain) = self.keychain.as_deref() {
            if let Err(e) = keychain.delete(&self.account(origin)) {
                tracing::warn!("{e}; an older key may remain in the keychain");
            }
        }
        Ok(Location::File(path))
    }

    /// Deletes the key file, its leftover temp files and, in keychain
    /// mode, the keychain item. The file goes first, so a keychain error
    /// never leaves it behind.
    pub fn remove(&self, origin: &str) -> Result<(), StoreError> {
        let file = self.remove_file(origin);
        if let Some(keychain) = self.keychain.as_deref() {
            keychain.delete(&self.account(origin))?;
        }
        file
    }

    fn remove_file(&self, origin: &str) -> Result<(), StoreError> {
        self.remove_temp_files(origin);
        let path = self.path(origin);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_err(&path)(e)),
            _ => Ok(()),
        }
    }

    /// Deletes `<name>.<pid>.tmp` files [`write_private`] left behind when
    /// a process was killed mid-save. Best effort.
    fn remove_temp_files(&self, origin: &str) {
        let name = file_name(origin);
        let Some(stem) = name.strip_suffix(".toml") else {
            return;
        };
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let file = entry.file_name();
            let Some(file) = file.to_str() else {
                continue;
            };
            let pid = file
                .strip_prefix(stem)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.strip_suffix(".tmp"));
            if pid.is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Create `dir` at 0700, or require an existing one to be ours and tighten it.
fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(io_err(dir))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::metadata(dir).map_err(io_err(dir))?;
        check_owner(meta.uid(), dir)?;
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(io_err(dir))?;
        }
    }
    Ok(())
}

/// The key file's text, `None` if there is none. It must be this user's;
/// with `strict` it must also be closed to other users.
fn read_file(path: &Path, strict: bool) -> Result<Option<Zeroizing<String>>, StoreError> {
    let mut file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(path)(e)),
        Ok(file) => file,
    };
    check_private(&file, path, strict)?;
    let mut text = Zeroizing::new(String::new());
    file.read_to_string(&mut text).map_err(io_err(path))?;
    Ok(Some(text))
}

/// Parse a record; one saved for another origin counts as absent.
fn parse(text: &str, origin: &str, source: &str) -> Result<Option<StoredDevice>, StoreError> {
    // `toml` errors quote the input, which holds the key: keep none of it.
    let device: StoredDevice =
        toml::from_str(text).map_err(|_| StoreError::Corrupt(source.into()))?;
    Ok((device.origin == origin).then_some(device))
}

#[cfg(unix)]
fn check_owner(owner: u32, path: &Path) -> Result<(), StoreError> {
    // SAFETY: geteuid takes no arguments and cannot fail.
    if owner != unsafe { libc::geteuid() } {
        let why = format!(
            "owned by another user (uid {owner}); set {CONFIG_DIR_ENV} to a directory you own"
        );
        return Err(StoreError::Insecure(path.display().to_string(), why));
    }
    Ok(())
}

/// Refuse a key file another user owns, and with `strict` one another
/// user can read or write.
fn check_private(file: &File, path: &Path, strict: bool) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata().map_err(io_err(path))?;
        check_owner(meta.uid(), path)?;
        let mode = meta.permissions().mode() & 0o777;
        if strict && mode & 0o077 != 0 {
            let why = format!(
                "other users can access it (mode {mode:o}). If nobody else could have copied it, \
                 run `chmod 600` on it; otherwise run `videocall-cli auth logout`, which revokes \
                 the device and deletes the file"
            );
            return Err(StoreError::Insecure(path.display().to_string(), why));
        }
    }
    let _ = (file, path, strict);
    Ok(())
}

/// Temp file, fsync, rename: a crash leaves the old or the new file, never a torn one.
fn write_private(path: &Path, contents: &[u8]) -> Result<(), StoreError> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = options.open(&tmp).and_then(|mut file| {
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    });
    result.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io_err(path)(e)
    })
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod keychain {
    use super::{StoreError, KEYCHAIN_SERVICE};
    use keyring::{Entry, Error};

    pub const AVAILABLE: bool = true;

    fn entry(account: &str) -> Result<Entry, StoreError> {
        Entry::new(KEYCHAIN_SERVICE, account).map_err(|e| StoreError::Keychain(e.to_string()))
    }

    pub fn get(account: &str) -> Result<Option<String>, StoreError> {
        match entry(account)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(StoreError::Keychain(e.to_string())),
        }
    }

    pub fn set(account: &str, value: &str) -> Result<(), StoreError> {
        entry(account)?
            .set_password(value)
            .map_err(|e| StoreError::Keychain(e.to_string()))
    }

    pub fn delete(account: &str) -> Result<(), StoreError> {
        match entry(account)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(StoreError::Keychain(e.to_string())),
        }
    }
}

/// No keychain: [`os_keychain`] is `None`, so these are never called.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[allow(dead_code)]
mod keychain {
    use super::StoreError;

    pub const AVAILABLE: bool = false;

    pub fn get(_: &str) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    pub fn set(_: &str, _: &str) -> Result<(), StoreError> {
        Err(StoreError::Keychain("no keychain on this platform".into()))
    }

    pub fn delete(_: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const API: &str = "https://api.example.com";

    fn device(origin: &str, key: &str) -> StoredDevice {
        StoredDevice {
            origin: origin.into(),
            device_id: "d".into(),
            fingerprint: "f".into(),
            name: "n".into(),
            user_id: "u".into(),
            user_name: "U".into(),
            private_key: SecretString::from(key.to_string()),
        }
    }

    fn file_store() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::with_dir(tmp.path().join("videocall"));
        (tmp, store)
    }

    #[test]
    fn round_trip_per_origin() {
        let (_tmp, store) = file_store();
        assert!(store.load(API).unwrap().is_none());
        store.save(&device(API, "seed-a")).unwrap();
        store
            .save(&device("http://localhost:8081", "seed-b"))
            .unwrap();
        let (a, location) = store.load(API).unwrap().unwrap();
        assert_eq!(a.private_key.expose_secret(), "seed-a");
        assert_eq!(location, Location::File(store.path(API)));
        assert!(!format!("{a:?}").contains("seed-a"));
        store.remove(API).unwrap();
        assert!(store.load(API).unwrap().is_none());
        let (b, _) = store.load("http://localhost:8081").unwrap().unwrap();
        assert_eq!(b.private_key.expose_secret(), "seed-b");
    }

    #[test]
    fn file_names_are_one_to_one_and_readable() {
        assert_eq!(
            file_name("https://api.videocall.rs"),
            "https_api.videocall.rs.toml"
        );
        assert_eq!(
            file_name("http://localhost:8081"),
            "http_localhost%3A8081.toml"
        );
        // Every pair that the one-character `_` mapping merged.
        for (a, b) in [
            ("https://x:8443", "https://x_8443"),
            ("https://a-b.example", "https_//a-b.example"),
            ("https://x", "https_x"),
            ("https://x", "https:__x"),
            ("http://[::1]:8081", "http://_::1_:8081"),
        ] {
            assert_ne!(file_name(a), file_name(b), "{a} vs {b}");
        }
        let (_tmp, store) = file_store();
        store.save(&device("https://x:8443", "seed-a")).unwrap();
        store.save(&device("https://x_8443", "seed-b")).unwrap();
        let (a, _) = store.load("https://x:8443").unwrap().unwrap();
        let (b, _) = store.load("https://x_8443").unwrap().unwrap();
        assert_eq!(a.private_key.expose_secret(), "seed-a");
        assert_eq!(b.private_key.expose_secret(), "seed-b");
    }

    #[test]
    fn remove_deletes_leftover_temp_files_of_that_key_only() {
        let (_tmp, store) = file_store();
        store.save(&device(API, "seed-a")).unwrap();
        store
            .save(&device("https://api.example.com:8443", "seed-b"))
            .unwrap();
        let stem = |origin: &str| file_name(origin).trim_end_matches(".toml").to_string();
        let leftover = store.dir.join(format!("{}.4242.tmp", stem(API)));
        let other = store
            .dir
            .join(format!("{}.4242.tmp", stem("https://api.example.com:8443")));
        let unrelated = store.dir.join(format!("{}.notes.tmp", stem(API)));
        for path in [&leftover, &other, &unrelated] {
            fs::write(path, "private_key = \"seed\"").unwrap();
        }

        store.remove(API).unwrap();

        assert!(!store.path(API).exists());
        assert!(!leftover.exists(), "a killed save's temp file is gone");
        assert!(other.exists(), "another origin's temp file stays");
        assert!(unrelated.exists(), "only <name>.<pid>.tmp is removed");
    }

    #[cfg(unix)]
    #[test]
    fn permissions_and_ownership() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, store) = file_store();
        fs::create_dir_all(&store.dir).unwrap();
        fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o755)).unwrap();
        store.save(&device(API, "seed-a")).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.dir), 0o700, "a loose config dir is tightened");
        assert_eq!(mode(&store.path(API)), 0o600);

        fs::set_permissions(store.path(API), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(store.load(API), Err(StoreError::Insecure(..))));
        let found = store.stored_keys(API);
        assert_eq!(found.devices.len(), 1, "still readable to revoke it");
        assert!(found.unreadable.is_empty());
        store.remove(API).unwrap();
        assert!(!store.path(API).exists(), "logout still works");

        assert!(check_owner(unsafe { libc::geteuid() }.wrapping_add(1), Path::new("/x")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn default_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let config = ConfigDir::from_env(|_| None, Some(home.path().into())).unwrap();
        let store = config.open(None).unwrap();
        let location = store.save(&device(API, "seed-a")).unwrap();
        let dir = home.path().join(DEFAULT_DIR_NAME);
        let path = dir.join(file_name(API));
        assert_eq!(location, Location::File(path.clone()));
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn corrupt_record_error_hides_contents() {
        let (_tmp, store) = file_store();
        store.save(&device(API, "seed-a")).unwrap();
        fs::write(store.path(API), "private_key = \"seed-a\"\nbroken").unwrap();
        let err = store.load(API).unwrap_err();
        assert!(
            matches!(err, StoreError::Corrupt(_)) && !err.to_string().contains("seed-a"),
            "{err}"
        );
        let found = store.stored_keys(API);
        assert!(found.devices.is_empty());
        assert!(matches!(
            found.unreadable[..],
            [(_, StoreError::Corrupt(_))]
        ));
    }

    fn config_dir() -> (tempfile::TempDir, ConfigDir) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cfg").display().to_string();
        let config =
            ConfigDir::from_env(move |k| (k == CONFIG_DIR_ENV).then(|| dir.clone()), None).unwrap();
        (tmp, config)
    }

    #[test]
    fn config_round_trip() {
        let (_tmp, config) = config_dir();
        assert_eq!(config.read_key_store().unwrap(), None);
        for kind in [KeyStore::Keychain, KeyStore::File] {
            let path = config.write_key_store(kind).unwrap();
            assert_eq!(path, config.config_path());
            assert_eq!(config.read_key_store().unwrap(), Some(kind));
        }
        assert_eq!(
            fs::read_to_string(config.config_path()).unwrap(),
            "version = 1\nkey_store = \"file\"\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(config.config_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn bad_configs_are_refused_with_the_file_named() {
        let (_tmp, config) = config_dir();
        config.write_key_store(KeyStore::File).unwrap();
        let path = config.config_path().display().to_string();
        for (text, says) in [
            (
                "version = 2\nkey_store = \"file\"\n",
                "upgrade videocall-cli",
            ),
            ("key_store = \"file\"\n", "missing `version = 1`"),
            ("version = 1\n", "missing key_store"),
            (
                "version = 1\nkey_store = \"vault\"\n",
                "\"file\" or \"keychain\"",
            ),
            (
                "version = 1\nkey_store = \"File\"\n",
                "\"file\" or \"keychain\"",
            ),
            ("not toml", ""),
        ] {
            fs::write(config.config_path(), text).unwrap();
            let err = config.read_key_store().unwrap_err();
            let message = err.to_string();
            assert!(matches!(err, StoreError::Config(..)), "{text}: {message}");
            assert!(message.starts_with(&path), "{text}: {message}");
            assert!(message.contains(says), "{text}: {message}");
            assert!(config.open(None).is_err(), "{text}");
        }
    }

    /// A hand-edited `key_store` is what the next open uses.
    #[test]
    fn the_config_picks_the_store() {
        struct NoKeychain;
        impl Keychain for NoKeychain {
            fn get(&self, _: &str) -> Result<Option<String>, StoreError> {
                Ok(None)
            }
            fn set(&self, _: &str, _: &str) -> Result<(), StoreError> {
                Ok(())
            }
            fn delete(&self, _: &str) -> Result<(), StoreError> {
                Ok(())
            }
        }
        let keychain = || Some(Arc::new(NoKeychain) as Arc<dyn Keychain>);
        let (_tmp, config) = config_dir();
        let store = config.open(keychain()).unwrap();
        assert_eq!(store.kind(), KeyStore::File, "no config: file");
        assert!(!config.config_path().exists(), "and no config is written");
        assert!(store.describe_kind().contains("the default"));

        fs::create_dir_all(config.dir()).unwrap();
        fs::write(
            config.config_path(),
            "version = 1\nkey_store = \"keychain\"\n",
        )
        .unwrap();
        let store = config.open(keychain()).unwrap();
        assert_eq!(store.kind(), KeyStore::Keychain);
        assert!(store.describe_kind().starts_with("keychain (set in "));

        fs::write(config.config_path(), "version = 1\nkey_store = \"file\"\n").unwrap();
        assert_eq!(config.open(keychain()).unwrap().kind(), KeyStore::File);
    }

    /// `key_store = "keychain"` where there is no keychain names the file.
    #[test]
    fn keychain_mode_without_a_keychain_is_an_error() {
        let (_tmp, config) = config_dir();
        config.write_key_store(KeyStore::Keychain).unwrap();
        let err = config.open(None).unwrap_err();
        assert!(matches!(err, StoreError::NoKeychain(_)), "{err}");
        let message = err.to_string();
        assert!(
            message.contains(&config.config_path().display().to_string()),
            "{message}"
        );
        assert!(message.contains("macOS and Windows only"), "{message}");
    }

    #[test]
    fn config_dir_resolution() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let home = Some(PathBuf::from("/home/u"));
        let at = |pairs| config_dir_from(env(pairs), home.clone());
        assert_eq!(
            at(&[(CONFIG_DIR_ENV, "/x"), ("XDG_CONFIG_HOME", "/y")]),
            Some("/x".into())
        );
        for ignored in [
            &[("XDG_CONFIG_HOME", "/y")][..],
            &[("APPDATA", "/a")],
            &[(CONFIG_DIR_ENV, "")],
        ] {
            assert_eq!(
                at(ignored),
                Some("/home/u/.videocall".into()),
                "{ignored:?}"
            );
        }
        assert_eq!(config_dir_from(env(&[]), None), None);
    }
}
