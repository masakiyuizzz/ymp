//! Credential file handling (`auth.json`).
//!
//! Security properties:
//! - the file is written atomically (private temp file → fsync → rename);
//! - the file mode is `0600` and its directory mode is `0700` (Unix);
//! - `AuthFile`'s `Debug` impl redacts the cookie and device id;
//! - parse errors never echo file content.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::parse::{now_ms, unique_suffix};
use super::types::{AccountSummary, ProviderError};

/// Current credential file schema version.
pub const AUTH_FILE_VERSION: u32 = 1;

/// On-disk credential record. Never use `Debug` output for logging cookies.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthFile {
    pub version: u32,
    /// Session cookie header value. Secret.
    pub cookie: String,
    /// Persisted CRIA device identity.
    pub device_id: String,
    /// Non-sensitive account summary for offline display.
    #[serde(default)]
    pub account: AccountSummary,
    pub updated_at_ms: i64,
}

impl AuthFile {
    pub fn new(
        cookie: impl Into<String>,
        device_id: impl Into<String>,
        account: AccountSummary,
    ) -> Self {
        Self {
            version: AUTH_FILE_VERSION,
            cookie: cookie.into(),
            device_id: device_id.into(),
            account,
            updated_at_ms: now_ms(),
        }
    }
}

impl fmt::Debug for AuthFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFile")
            .field("version", &self.version)
            .field("cookie", &"<redacted>")
            .field("device_id", &"<redacted>")
            .field("account", &self.account)
            .field("updated_at_ms", &self.updated_at_ms)
            .finish()
    }
}

/// Parse credential JSON; rejects malformed content, unknown versions and empty cookies.
pub fn parse_auth_json(raw: &str) -> Result<AuthFile, ProviderError> {
    let file: AuthFile = serde_json::from_str(raw).map_err(|_| ProviderError::Storage {
        detail: "credential file is malformed".to_string(),
    })?;
    if file.version != AUTH_FILE_VERSION {
        return Err(ProviderError::Storage {
            detail: "unsupported credential file version".to_string(),
        });
    }
    if file.cookie.trim().is_empty() {
        return Err(ProviderError::Storage {
            detail: "credential file has no session".to_string(),
        });
    }
    Ok(file)
}

/// Serialize a credential record to pretty JSON.
pub fn serialize_auth(file: &AuthFile) -> Result<String, ProviderError> {
    serde_json::to_string_pretty(file).map_err(|_| ProviderError::Storage {
        detail: "could not encode credential file".to_string(),
    })
}

/// Load credentials; `Ok(None)` when the file does not exist.
pub fn load_auth(path: &Path) -> Result<Option<AuthFile>, ProviderError> {
    match fs::read_to_string(path) {
        Ok(raw) => parse_auth_json(&raw).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ProviderError::Storage {
            detail: format!("could not read credential file ({})", err.kind()),
        }),
    }
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> Result<(), ProviderError> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir).map_err(|err| ProviderError::Storage {
        detail: format!("could not create credential directory ({})", err.kind()),
    })?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
        ProviderError::Storage {
            detail: format!("could not secure credential directory ({})", err.kind()),
        }
    })
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> Result<(), ProviderError> {
    fs::create_dir_all(dir).map_err(|err| ProviderError::Storage {
        detail: format!("could not create credential directory ({})", err.kind()),
    })
}

/// Atomically write the credential file with mode `0600` (directory `0700`).
///
/// Writes a private temp file in the same directory, fsyncs it, then renames
/// over the destination. On failure the temp file is removed and the previous
/// credentials remain untouched.
pub fn save_auth(path: &Path, file: &AuthFile) -> Result<(), ProviderError> {
    let data = serialize_auth(file)?;
    let Some(parent) = path.parent() else {
        return Err(ProviderError::Storage {
            detail: "invalid credential path".to_string(),
        });
    };
    ensure_private_dir(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("auth.json");
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        unique_suffix()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = options.open(&tmp_path)?;
        handle.write_all(data.as_bytes())?;
        handle.write_all(b"\n")?;
        handle.sync_all()?;
        drop(handle);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp_path, path)?;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(ProviderError::Storage {
            detail: format!("could not write credential file ({})", err.kind()),
        });
    }
    Ok(())
}

/// Delete the credential file (idempotent).
pub fn delete_auth(path: &Path) -> Result<(), ProviderError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ProviderError::Storage {
            detail: format!("could not remove credential file ({})", err.kind()),
        }),
    }
}

/// `(modified, len)` stamp used to notice external credential changes.
pub fn auth_file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((meta.modified().ok()?, meta.len()))
}

/// True when the credential file is mode `0600` (Unix).
#[cfg(unix)]
pub fn auth_file_is_private(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.permissions().mode() & 0o777 == 0o600)
        .unwrap_or(false)
}

/// True when the credential directory is mode `0700` (Unix).
#[cfg(unix)]
pub fn auth_dir_is_private(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.parent()
        .and_then(|dir| fs::metadata(dir).ok())
        .map(|meta| meta.permissions().mode() & 0o777 == 0o700)
        .unwrap_or(false)
}
