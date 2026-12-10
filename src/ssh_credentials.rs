use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io, net::Ipv4Addr, ptr, slice};
use windows_sys::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredFree, CredReadW, CredWriteW,
    },
};
use zeroize::{Zeroize, Zeroizing};

const LAST_TARGET: &str = "SteamFrame6GHzTool/SSH/v1/last-target";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    pub ip: Ipv4Addr,
    pub username: String,
}

impl Target {
    pub fn from_fields(ip: &str, username: &str) -> Option<Self> {
        let username = username.trim();
        if username.is_empty() {
            return None;
        }
        Some(Self { ip: ip.trim().parse().ok()?, username: username.into() })
    }

    fn credential_name(&self, fingerprint: &str) -> String {
        // Windows compares target names case-insensitively. SSH usernames and fingerprints are case-sensitive.
        let mut key = Sha256::new();
        key.update((self.username.len() as u64).to_be_bytes());
        key.update(self.username.as_bytes());
        key.update(fingerprint.as_bytes());
        format!("SteamFrame6GHzTool/SSH/v1/{}/{:x}", self.ip, key.finalize())
    }
}

pub(crate) struct SavedPassword {
    pub target: Target,
    pub fingerprint: String,
    pub password: Zeroizing<String>,
}

pub(crate) fn last_target() -> io::Result<Option<Target>> {
    read(LAST_TARGET)?
        .map(|data| serde_json::from_slice(&data).map_err(io::Error::from))
        .transpose()
}

pub(crate) fn load(target: Target, fingerprint: String) -> io::Result<Option<SavedPassword>> {
    let Some(bytes) = read(&target.credential_name(&fingerprint))? else { return Ok(None) };
    let password = str::from_utf8(&bytes).map_err(io::Error::other)?;
    Ok((!password.is_empty()).then(|| SavedPassword {
        target,
        fingerprint,
        password: Zeroizing::new(password.to_owned()),
    }))
}

pub(crate) fn save(target: &Target, fingerprint: &str, password: &str) -> io::Result<()> {
    write(&target.credential_name(fingerprint), password.as_bytes())?;
    write(LAST_TARGET, &serde_json::to_vec(target)?)
}

fn read(name: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let mut credential = ptr::null_mut();
    // CredReadW returns a single writable allocation owned by the caller, freed with CredFree.
    unsafe {
        if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) { Ok(None) } else { Err(error) };
        }
        let data = &mut *credential;
        let bytes = if data.CredentialBlobSize == 0 {
            Vec::new()
        } else {
            let blob = slice::from_raw_parts_mut(data.CredentialBlob, data.CredentialBlobSize as usize);
            let bytes = blob.to_vec();
            blob.zeroize();
            bytes
        };
        CredFree(credential.cast());
        Ok(Some(Zeroizing::new(bytes)))
    }
}

fn write(name: &str, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "凭据超过 Windows 允许的长度"));
    }
    let mut name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: name.as_mut_ptr(),
        CredentialBlobSize: bytes.len() as u32,
        CredentialBlob: bytes.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..CREDENTIALW::default()
    };
    // CredWriteW reads the buffers synchronously and copies the credential into the current user's store.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Target;

    #[test]
    fn credential_key_is_scoped_to_address_exact_username_and_host_key() {
        let target = Target::from_fields(" 192.0.2.1 ", " steamos ").unwrap();
        let name = target.credential_name("SHA256:test");
        assert_eq!(name, Target::from_fields("192.0.2.1", "steamos").unwrap().credential_name("SHA256:test"));
        assert_ne!(name, Target::from_fields("192.0.2.2", "steamos").unwrap().credential_name("SHA256:test"));
        assert_ne!(name, Target::from_fields("192.0.2.1", "SteamOS").unwrap().credential_name("SHA256:test"));
        assert_ne!(name, target.credential_name("SHA256:Test"));
    }
}
