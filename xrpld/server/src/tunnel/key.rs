//! The public URL identity: an Ed25519 key kept in
//! `[database_path]/public_url.key` (32-byte seed, hex, mode 0600).
//!
//! The key is separate from the node identity and validator keys. It only
//! proves ownership of the name at the relay.

use std::path::{Path, PathBuf};

use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};

/// File name inside `[database_path]`.
pub const KEY_FILE_NAME: &str = "public_url.key";

/// Where the key lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyLocation {
    File(PathBuf),
    /// No `[database_path]` and no `key_file`: the key lives in memory and
    /// the name does not survive a restart.
    Memory,
}

/// The loaded key. `Debug` never prints the secret.
pub struct PublicUrlKey {
    signing: SigningKey,
}

impl std::fmt::Debug for PublicUrlKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicUrlKey")
            .field("public_key", &self.public_key_b64())
            .finish_non_exhaustive()
    }
}

impl PublicUrlKey {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed),
        }
    }

    pub fn generate() -> Result<Self, String> {
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed).map_err(|error| format!("no system randomness: {error}"))?;
        let key = Self::from_seed(seed);
        seed.fill(0);
        Ok(key)
    }

    /// Raw 32-byte public key, base64url without padding.
    pub fn public_key_b64(&self) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(self.signing.verifying_key().as_bytes())
    }

    /// Ed25519 signature over `message`, base64url without padding.
    pub fn sign_b64(&self, message: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(self.signing.sign(message).to_bytes())
    }

    /// Load the key at `location`, creating it when the file does not exist.
    pub fn load_or_create(location: &KeyLocation) -> Result<Self, String> {
        match location {
            KeyLocation::Memory => Self::generate(),
            KeyLocation::File(path) => load_or_create_file(path),
        }
    }
}

fn load_or_create_file(path: &Path) -> Result<PublicUrlKey, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => read_key_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => create_key_file(path),
        Err(error) => Err(format!(
            "cannot read public URL key file {}: {error}",
            path.display()
        )),
    }
}

fn read_key_file(path: &Path) -> Result<PublicUrlKey, String> {
    let text = read_private_file(path)?;
    let seed = decode_seed(text.trim()).ok_or_else(|| {
        format!(
            "public URL key file {} is not a 32-byte hex seed (the file is left unchanged)",
            path.display()
        )
    })?;
    Ok(PublicUrlKey::from_seed(seed))
}

/// A key file is a few dozen bytes; anything much bigger is not one.
const MAX_KEY_FILE: u64 = 4096;

/// Read the key file. On Unix the checks are made on the opened handle, so
/// the file read is the file checked: the final path component is opened
/// with `O_NOFOLLOW` (a symlink fails), then `fstat` must show a regular
/// file owned by this user with no group or other permission bits.
#[cfg(unix)]
fn read_private_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let cannot_read = |error: std::io::Error| {
        format!(
            "cannot read public URL key file {}: {error}",
            path.display()
        )
    };
    // O_NONBLOCK: a FIFO swapped in must not hang the open; fstat refuses it.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            // ELOOP (Linux, macOS) or EMLINK (FreeBSD): the path is a symlink.
            Some(libc::ELOOP | libc::EMLINK) => not_regular(path),
            _ => cannot_read(error),
        })?;
    let metadata = file.metadata().map_err(cannot_read)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    check_key_metadata(
        path,
        metadata.file_type().is_file(),
        metadata.mode(),
        metadata.uid(),
        euid,
    )?;
    let mut text = String::new();
    file.take(MAX_KEY_FILE)
        .read_to_string(&mut text)
        .map_err(cannot_read)?;
    Ok(text)
}

#[cfg(not(unix))]
fn read_private_file(path: &Path) -> Result<String, String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot read public URL key file {}: {error}",
            path.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(not_regular(path));
    }
    std::fs::read_to_string(path).map_err(|error| {
        format!(
            "cannot read public URL key file {}: {error}",
            path.display()
        )
    })
}

fn not_regular(path: &Path) -> String {
    format!(
        "public URL key file {} is not a regular file (symlinks are refused)",
        path.display()
    )
}

/// The checks on the opened key file: a regular file, owned by `euid`, with
/// no group or other permission bits.
#[cfg(unix)]
fn check_key_metadata(
    path: &Path,
    is_file: bool,
    mode: u32,
    uid: u32,
    euid: u32,
) -> Result<(), String> {
    if !is_file {
        return Err(not_regular(path));
    }
    let mode = mode & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "public URL key file {} is readable by group or others (mode {mode:03o}); \
             run `chmod 600 {}`",
            path.display(),
            path.display()
        ));
    }
    if uid != euid {
        return Err(format!(
            "public URL key file {} is owned by uid {uid}, not by this user (uid {euid})",
            path.display()
        ));
    }
    Ok(())
}

/// Write a fresh key without ever replacing an existing file: the seed goes
/// to a private temporary file (`create_new`, mode 0600) which is then
/// hard-linked to `path`; the link fails if `path` appeared meanwhile.
fn create_key_file(path: &Path) -> Result<PublicUrlKey, String> {
    use std::io::Write;

    let mut seed = [0_u8; 32];
    getrandom::fill(&mut seed).map_err(|error| format!("no system randomness: {error}"))?;
    let mut text = encode_hex(&seed);
    text.push('\n');

    let file_name = path
        .file_name()
        .ok_or_else(|| format!("public URL key path {} has no file name", path.display()))?;
    let mut temp_name = file_name.to_os_string();
    temp_name.push(format!(".tmp-{}", std::process::id()));
    let temp_path = path.with_file_name(temp_name);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write = |options: &std::fs::OpenOptions| -> std::io::Result<()> {
        let mut file = options.open(&temp_path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    let written = write(&options);
    text.replace_range(.., &"0".repeat(text.len()));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!(
            "cannot create public URL key file {}: {error}",
            path.display()
        ));
    }
    let linked = std::fs::hard_link(&temp_path, path);
    let _ = std::fs::remove_file(&temp_path);
    match linked {
        Ok(()) => {
            tracing::info!(target: "server", path = %path.display(), "Created public URL key file");
            let key = PublicUrlKey::from_seed(seed);
            seed.fill(0);
            Ok(key)
        }
        // Another process created it first: use that one, never replace it.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_key_file(path),
        Err(error) => Err(format!(
            "cannot create public URL key file {}: {error}",
            path.display()
        )),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn decode_seed(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let digit = |byte: u8| -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    };
    let mut seed = [0_u8; 32];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        seed[index] = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(seed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(tag: &str) -> PathBuf {
        crate::tunnel::tests::temp_dir(tag)
    }

    #[test]
    fn key_file_is_created_0600_and_reused() {
        let dir = temp_dir("key");
        let path = dir.join(KEY_FILE_NAME);
        let location = KeyLocation::File(path.clone());
        let first = PublicUrlKey::load_or_create(&location).expect("create");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let contents = std::fs::read_to_string(&path).expect("read");
        assert_eq!(contents.trim().len(), 64);
        let second = PublicUrlKey::load_or_create(&location).expect("reuse");
        assert_eq!(first.public_key_b64(), second.public_key_b64());
        assert_eq!(std::fs::read_to_string(&path).expect("read"), contents);
        // No temporary files are left behind.
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn readable_key_file_is_refused_and_left_alone() {
        let dir = temp_dir("perm");
        let path = dir.join(KEY_FILE_NAME);
        let location = KeyLocation::File(path.clone());
        PublicUrlKey::load_or_create(&location).expect("create");
        let contents = std::fs::read_to_string(&path).expect("read");
        for mode in [0o644, 0o640, 0o604, 0o660] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
            let error = PublicUrlKey::load_or_create(&location).unwrap_err();
            assert!(error.contains("readable by group or others"), "{error}");
        }
        assert_eq!(std::fs::read_to_string(&path).expect("read"), contents);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn invalid_key_file_is_never_overwritten() {
        let dir = temp_dir("bad");
        let path = dir.join(KEY_FILE_NAME);
        std::fs::write(&path, "not a key\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let error = PublicUrlKey::load_or_create(&KeyLocation::File(path.clone())).unwrap_err();
        assert!(error.contains("not a 32-byte hex seed"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "not a key\n");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn symlinked_key_file_is_refused() {
        let dir = temp_dir("link");
        let target = dir.join("elsewhere");
        PublicUrlKey::load_or_create(&KeyLocation::File(target.clone())).expect("create");
        let path = dir.join(KEY_FILE_NAME);
        std::os::unix::fs::symlink(&target, &path).expect("symlink");
        let error = PublicUrlKey::load_or_create(&KeyLocation::File(path)).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The path flips between a private key file and a symlink to another
    /// private key file. The key behind the symlink must never be loaded:
    /// the file checked has to be the file read.
    #[test]
    fn key_behind_a_swapped_in_symlink_is_never_read() {
        let dir = temp_dir("swap");
        let own = dir.join("own.key");
        let other = dir.join("other.key");
        let own_key = PublicUrlKey::load_or_create(&KeyLocation::File(own.clone()))
            .expect("own")
            .public_key_b64();
        let other_key = PublicUrlKey::load_or_create(&KeyLocation::File(other.clone()))
            .expect("other")
            .public_key_b64();
        let path = dir.join(KEY_FILE_NAME);
        std::fs::hard_link(&own, &path).expect("link");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = std::thread::spawn({
            let (dir, own, other, path, stop) = (
                dir.clone(),
                own.clone(),
                other.clone(),
                path.clone(),
                stop.clone(),
            );
            move || {
                let staged = dir.join("staged");
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::os::unix::fs::symlink(&other, &staged).expect("symlink");
                    std::fs::rename(&staged, &path).expect("rename");
                    std::fs::hard_link(&own, &staged).expect("hard link");
                    std::fs::rename(&staged, &path).expect("rename");
                }
            }
        });
        let location = KeyLocation::File(path);
        let (mut own_loads, mut other_loads) = (0, 0);
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_secs(2) {
            match PublicUrlKey::load_or_create(&location) {
                Ok(key) if key.public_key_b64() == own_key => own_loads += 1,
                Ok(key) if key.public_key_b64() == other_key => other_loads += 1,
                Ok(_) => panic!("an unknown key was loaded"),
                Err(error) => assert!(error.contains("not a regular file"), "{error}"),
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        swapper.join().expect("swapper");
        assert!(own_loads > 0, "the regular key file loads");
        assert_eq!(other_loads, 0, "a key behind a symlink was read");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn key_file_of_another_owner_is_refused() {
        let path = Path::new("/k");
        assert!(check_key_metadata(path, true, 0o100600, 501, 501).is_ok());
        let error = check_key_metadata(path, true, 0o100600, 0, 501).unwrap_err();
        assert!(error.contains("owned by uid 0"), "{error}");
        let error = check_key_metadata(path, true, 0o100640, 501, 501).unwrap_err();
        assert!(error.contains("readable by group or others"), "{error}");
        let error = check_key_metadata(path, false, 0o010600, 501, 501).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn fifo_key_file_is_refused_without_blocking() {
        let dir = temp_dir("fifo");
        let path = dir.join(KEY_FILE_NAME);
        let status = std::process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let error = PublicUrlKey::load_or_create(&KeyLocation::File(path)).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn signature_verifies_and_debug_hides_the_secret() {
        let key = PublicUrlKey::from_seed([7; 32]);
        let signature = key.sign_b64(b"hello");
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let public: [u8; 32] = engine
            .decode(key.public_key_b64())
            .expect("b64")
            .try_into()
            .expect("32 bytes");
        let signature: [u8; 64] = engine
            .decode(signature)
            .expect("b64")
            .try_into()
            .expect("64");
        ed25519_dalek::VerifyingKey::from_bytes(&public)
            .expect("public key")
            .verify_strict(b"hello", &ed25519_dalek::Signature::from_bytes(&signature))
            .expect("signature verifies");
        let debug = format!("{key:?}");
        assert!(!debug.contains(&encode_hex(&[7; 32])));
        assert!(!debug.contains("07070707"));
    }
}
