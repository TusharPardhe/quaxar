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
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot read public URL key file {}: {error}",
            path.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "public URL key file {} is not a regular file (symlinks are refused)",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "public URL key file {} is readable by group or others (mode {mode:03o}); \
                 run `chmod 600 {}`",
                path.display(),
                path.display()
            ));
        }
    }
    let text = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "cannot read public URL key file {}: {error}",
            path.display()
        )
    })?;
    let seed = decode_seed(text.trim()).ok_or_else(|| {
        format!(
            "public URL key file {} is not a 32-byte hex seed (the file is left unchanged)",
            path.display()
        )
    })?;
    Ok(PublicUrlKey::from_seed(seed))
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
