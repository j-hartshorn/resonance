use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use rustix::fd::OwnedFd;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, fstat, open, openat, renameat, renameat_with,
    statat, unlinkat,
};
use sha2::Sha256;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::peer_media::{self, PeerMedia};

const PREFIX: &str = "resonance://join/";
const VERSION: u8 = 2;
const MIN_ENDPOINTS: usize = 1;
const MAX_ENDPOINTS: usize = 16;
const SECRET_LEN: usize = 32;
const MAX_PAYLOAD_LEN: usize = 2 + 6 * MAX_ENDPOINTS + peer_media::MAX_ENCODED_LEN + SECRET_LEN;
pub(super) const MAX_URI_LEN: usize = PREFIX.len() + (MAX_PAYLOAD_LEN * 4).div_ceil(3);
const HKDF_SALT: &[u8] = b"resonance/direct-link/v2";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Capability {
    endpoints: Vec<SocketAddrV4>,
    media: PeerMedia,
    secret: [u8; SECRET_LEN],
}

impl Capability {
    pub(super) fn mint(
        endpoints: impl IntoIterator<Item = SocketAddrV4>,
        media: PeerMedia,
    ) -> Result<Self, CapabilityError> {
        let mut secret = [0; SECRET_LEN];
        getrandom::fill(&mut secret).map_err(CapabilityError::Random)?;
        Self::with_secret(endpoints.into_iter().collect(), media, secret)
    }

    #[cfg(test)]
    pub(super) fn mint_test(
        endpoints: impl IntoIterator<Item = SocketAddrV4>,
    ) -> Result<Self, CapabilityError> {
        Self::mint(endpoints, test_media())
    }

    fn with_secret(
        mut endpoints: Vec<SocketAddrV4>,
        media: PeerMedia,
        secret: [u8; SECRET_LEN],
    ) -> Result<Self, CapabilityError> {
        endpoints.sort_unstable_by_key(endpoint_key);
        endpoints.dedup();
        validate_endpoints(&endpoints)?;
        Ok(Self {
            endpoints,
            media,
            secret,
        })
    }

    pub(super) fn parse(uri: &str) -> Result<Self, CapabilityError> {
        if uri.len() > MAX_URI_LEN {
            return Err(CapabilityError::InvalidEncoding);
        }
        let encoded = uri
            .strip_prefix(PREFIX)
            .ok_or(CapabilityError::InvalidEncoding)?;
        let payload = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| CapabilityError::InvalidEncoding)?;
        if URL_SAFE_NO_PAD.encode(&payload) != encoded {
            return Err(CapabilityError::InvalidEncoding);
        }
        Self::from_payload(&payload)
    }

    fn from_payload(payload: &[u8]) -> Result<Self, CapabilityError> {
        let (&[version, endpoint_count], rest) = payload
            .split_first_chunk()
            .ok_or(CapabilityError::InvalidShape)?;
        if version != VERSION {
            return Err(CapabilityError::UnknownVersion);
        }
        let endpoint_count = usize::from(endpoint_count);
        if !(MIN_ENDPOINTS..=MAX_ENDPOINTS).contains(&endpoint_count) {
            return Err(CapabilityError::InvalidShape);
        }
        let (encoded_endpoints, rest) = rest
            .split_at_checked(6 * endpoint_count)
            .ok_or(CapabilityError::InvalidShape)?;
        let (media, secret) = PeerMedia::decode(rest).map_err(|_| CapabilityError::InvalidShape)?;
        let secret = secret
            .try_into()
            .map_err(|_| CapabilityError::InvalidShape)?;

        let mut endpoints = Vec::with_capacity(endpoint_count);
        for encoded in encoded_endpoints.as_chunks::<6>().0 {
            let address = Ipv4Addr::new(encoded[0], encoded[1], encoded[2], encoded[3]);
            let port = u16::from_be_bytes([encoded[4], encoded[5]]);
            endpoints.push(SocketAddrV4::new(address, port));
        }
        validate_endpoints(&endpoints)?;
        if !endpoints
            .windows(2)
            .all(|pair| endpoint_key(&pair[0]) < endpoint_key(&pair[1]))
        {
            return Err(CapabilityError::NonCanonicalEndpoints);
        }

        Ok(Self {
            endpoints,
            media,
            secret,
        })
    }

    pub(super) fn media(&self) -> &PeerMedia {
        &self.media
    }

    pub(super) fn endpoints(&self) -> &[SocketAddrV4] {
        &self.endpoints
    }

    pub(super) fn to_uri(&self) -> String {
        let mut payload = Vec::with_capacity(MAX_PAYLOAD_LEN);
        payload.push(VERSION);
        payload.push(self.endpoints.len() as u8);
        for endpoint in &self.endpoints {
            payload.extend_from_slice(&endpoint.ip().octets());
            payload.extend_from_slice(&endpoint.port().to_be_bytes());
        }
        self.media.encode_into(&mut payload);
        payload.extend_from_slice(&self.secret);
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(payload))
    }

    pub(super) fn context(&self) -> Context {
        Context(self.derive(b"context"))
    }

    pub(super) fn minter_to_joiner_key(&self) -> MinterToJoinerKey {
        MinterToJoinerKey(self.derive(b"bootstrap/minter-to-joiner"))
    }

    pub(super) fn joiner_to_minter_key(&self) -> JoinerToMinterKey {
        JoinerToMinterKey(self.derive(b"bootstrap/joiner-to-minter"))
    }

    pub(super) fn replace_file(&self, destination: &Path) -> Result<(), FileError> {
        self.replace_file_impl(destination, || {})
    }

    fn replace_file_impl(
        &self,
        destination: &Path,
        after_temporary_created: impl FnOnce(),
    ) -> Result<(), FileError> {
        let destination = DirectoryEntry::open(destination)?;
        destination.check_replaceable()?;
        let (mut temporary, mut file) = destination.create_temporary()?;
        after_temporary_created();
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(self.to_uri().as_bytes())?;
        file.sync_all()?;
        drop(file);
        destination.check_replaceable()?;
        renameat(
            &destination.directory,
            &temporary.name,
            &destination.directory,
            &destination.name,
        )
        .map_err(FileError::from_errno)?;
        temporary.keep();
        Ok(())
    }

    #[cfg(test)]
    fn replace_file_with_hook(
        &self,
        destination: &Path,
        after_temporary_created: impl FnOnce(),
    ) -> Result<(), FileError> {
        self.replace_file_impl(destination, after_temporary_created)
    }

    pub(super) fn cleanup_file(&self, destination: &Path) -> Result<Cleanup, FileError> {
        self.cleanup_file_impl(destination, |_| {}, |_| {})
    }

    fn cleanup_file_impl(
        &self,
        destination: &Path,
        before_capture: impl FnOnce(&OsStr),
        before_remove: impl FnOnce(&OsStr),
    ) -> Result<Cleanup, FileError> {
        let destination = DirectoryEntry::open(destination)?;
        before_capture(&destination.name);
        let Some(mut quarantine) = QuarantinedEntry::capture(destination)? else {
            return Ok(Cleanup::Missing);
        };

        let descriptor = match openat(
            &quarantine.destination.directory,
            &quarantine.name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(descriptor) => descriptor,
            Err(_) => return quarantine.restore_not_owned(),
        };
        let opened = fstat(&descriptor).map_err(FileError::from_errno)?;
        if !FileType::from_raw_mode(opened.st_mode).is_file() {
            return quarantine.restore_not_owned();
        }

        let expected = self.to_uri();
        let mut actual = Vec::with_capacity(expected.len() + 1);
        let file = File::from(descriptor);
        if let Err(error) = (&file)
            .take((expected.len() + 1) as u64)
            .read_to_end(&mut actual)
        {
            quarantine.restore()?;
            return Err(error.into());
        }
        if actual != expected.as_bytes() {
            return quarantine.restore_not_owned();
        }

        before_remove(&quarantine.name);
        let current = match statat(
            &quarantine.destination.directory,
            &quarantine.name,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(current) => current,
            Err(rustix::io::Errno::NOENT) => return Ok(Cleanup::NotOwned),
            Err(error) => {
                quarantine.restore()?;
                return Err(FileError::from_errno(error));
            }
        };
        if !FileType::from_raw_mode(current.st_mode).is_file()
            || current.st_dev != opened.st_dev
            || current.st_ino != opened.st_ino
        {
            return quarantine.restore_not_owned();
        }

        unlinkat(
            &quarantine.destination.directory,
            &quarantine.name,
            AtFlags::empty(),
        )
        .map_err(FileError::from_errno)?;
        quarantine.keep_removed();
        Ok(Cleanup::Removed)
    }

    #[cfg(test)]
    fn cleanup_file_with_hooks(
        &self,
        destination: &Path,
        before_capture: impl FnOnce(&OsStr),
        before_remove: impl FnOnce(&OsStr),
    ) -> Result<Cleanup, FileError> {
        self.cleanup_file_impl(destination, before_capture, before_remove)
    }

    pub(super) fn derive<const N: usize>(&self, info: &[u8]) -> [u8; N] {
        let mut output = [0; N];
        Hkdf::<Sha256>::new(Some(HKDF_SALT), &self.secret)
            .expand(info, &mut output)
            .expect("fixed HKDF output length is valid");
        output
    }
}

impl fmt::Debug for Capability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Capability")
            .field("endpoints", &self.endpoints)
            .field("media", &self.media)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted capability>")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Context([u8; 16]);
#[derive(Clone, PartialEq, Eq)]
pub(super) struct MinterToJoinerKey([u8; 32]);
#[derive(Clone, PartialEq, Eq)]
pub(super) struct JoinerToMinterKey([u8; 32]);

impl Context {
    pub(super) fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl MinterToJoinerKey {
    pub(super) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl JoinerToMinterKey {
    pub(super) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Context(<redacted>)")
    }
}

impl fmt::Debug for MinterToJoinerKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MinterToJoinerKey(<redacted>)")
    }
}

impl fmt::Debug for JoinerToMinterKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JoinerToMinterKey(<redacted>)")
    }
}

#[derive(Debug)]
pub(super) enum CapabilityError {
    InvalidEncoding,
    UnknownVersion,
    InvalidShape,
    InvalidEndpoint,
    NonCanonicalEndpoints,
    Random(getrandom::Error),
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEncoding => formatter.write_str("invalid capability encoding"),
            Self::UnknownVersion => formatter.write_str("unsupported capability version"),
            Self::InvalidShape => formatter.write_str("invalid capability shape"),
            Self::InvalidEndpoint => formatter.write_str("invalid capability endpoint"),
            Self::NonCanonicalEndpoints => {
                formatter.write_str("non-canonical capability endpoints")
            }
            Self::Random(error) => write!(formatter, "random generation failed: {error}"),
        }
    }
}

impl std::error::Error for CapabilityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum FileError {
    InvalidDestination,
    DestinationNotRegular,
    Random(getrandom::Error),
    Io(io::Error),
}

impl fmt::Display for FileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDestination => formatter.write_str("invalid capability destination"),
            Self::DestinationNotRegular => {
                formatter.write_str("capability destination is not a regular file")
            }
            Self::Random(error) => write!(formatter, "random generation failed: {error}"),
            Self::Io(error) => write!(formatter, "capability file operation failed: {error}"),
        }
    }
}

impl std::error::Error for FileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl FileError {
    fn from_errno(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}

impl From<io::Error> for FileError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cleanup {
    Removed,
    Missing,
    NotOwned,
}

fn validate_endpoints(endpoints: &[SocketAddrV4]) -> Result<(), CapabilityError> {
    if !(MIN_ENDPOINTS..=MAX_ENDPOINTS).contains(&endpoints.len()) {
        return Err(CapabilityError::InvalidShape);
    }
    if endpoints
        .iter()
        .any(|endpoint| endpoint.port() == 0 || !is_allowed_address(*endpoint.ip()))
    {
        return Err(CapabilityError::InvalidEndpoint);
    }
    Ok(())
}

fn is_allowed_address(address: Ipv4Addr) -> bool {
    !address.is_unspecified()
        && !address.is_broadcast()
        && !address.is_multicast()
        && !address.is_link_local()
}

fn endpoint_key(endpoint: &SocketAddrV4) -> (u32, u16) {
    (u32::from(*endpoint.ip()), endpoint.port())
}

struct DirectoryEntry {
    directory: OwnedFd,
    name: OsString,
}

impl DirectoryEntry {
    fn open(path: &Path) -> Result<Self, FileError> {
        let name = path
            .file_name()
            .filter(|name| !name.is_empty())
            .ok_or(FileError::InvalidDestination)?
            .to_owned();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let directory = open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(FileError::from_errno)?;
        Ok(Self { directory, name })
    }

    fn check_replaceable(&self) -> Result<(), FileError> {
        match statat(&self.directory, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(metadata) if FileType::from_raw_mode(metadata.st_mode).is_file() => Ok(()),
            Ok(_) => Err(FileError::DestinationNotRegular),
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(error) => Err(FileError::from_errno(error)),
        }
    }

    fn create_temporary(&self) -> Result<(TemporaryEntry<'_>, File), FileError> {
        for _ in 0..16 {
            let name = random_entry_name("tmp")?;
            match openat(
                &self.directory,
                &name,
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(descriptor) => {
                    let temporary = TemporaryEntry {
                        directory: &self.directory,
                        name,
                        remove: true,
                    };
                    return Ok((temporary, File::from(descriptor)));
                }
                Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(FileError::from_errno(error)),
            }
        }
        Err(FileError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a temporary capability file",
        )))
    }
}

fn random_entry_name(kind: &str) -> Result<OsString, FileError> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(FileError::Random)?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(".resonance-capability-{suffix}.{kind}").into())
}

struct TemporaryEntry<'a> {
    directory: &'a OwnedFd,
    name: OsString,
    remove: bool,
}

impl TemporaryEntry<'_> {
    fn keep(&mut self) {
        self.remove = false;
    }
}

impl Drop for TemporaryEntry<'_> {
    fn drop(&mut self) {
        if self.remove {
            let _ = unlinkat(self.directory, &self.name, AtFlags::empty());
        }
    }
}

struct QuarantinedEntry {
    destination: DirectoryEntry,
    name: OsString,
    restore: bool,
}

impl QuarantinedEntry {
    fn capture(destination: DirectoryEntry) -> Result<Option<Self>, FileError> {
        for _ in 0..16 {
            let name = random_entry_name("quarantine")?;
            match renameat_with(
                &destination.directory,
                &destination.name,
                &destination.directory,
                &name,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    return Ok(Some(Self {
                        destination,
                        name,
                        restore: true,
                    }));
                }
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(FileError::from_errno(error)),
            }
        }
        Err(FileError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a capability quarantine entry",
        )))
    }

    fn restore(&mut self) -> Result<(), FileError> {
        renameat_with(
            &self.destination.directory,
            &self.name,
            &self.destination.directory,
            &self.destination.name,
            RenameFlags::NOREPLACE,
        )
        .map_err(FileError::from_errno)?;
        self.restore = false;
        Ok(())
    }

    fn restore_not_owned(mut self) -> Result<Cleanup, FileError> {
        self.restore()?;
        Ok(Cleanup::NotOwned)
    }

    fn keep_removed(&mut self) {
        self.restore = false;
    }
}

impl Drop for QuarantinedEntry {
    fn drop(&mut self) {
        if self.restore {
            let _ = renameat_with(
                &self.destination.directory,
                &self.name,
                &self.destination.directory,
                &self.destination.name,
                RenameFlags::NOREPLACE,
            );
        }
    }
}

#[cfg(test)]
fn test_media() -> PeerMedia {
    let host = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9);
    PeerMedia::new(vec![host], None, [0; peer_media::FINGERPRINT_LEN]).expect("valid test media")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::net::Ipv4Addr;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const VECTOR_HEX: &str = "02027f0000011b59c0a80102ffff0101c0a801021770cb0071051771202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const VECTOR_URI: &str = "resonance://join/AgJ_AAABG1nAqAEC__8BAcCoAQIXcMsAcQUXcSAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    #[test]
    fn canonical_uri_and_hkdf_vectors_are_exact() {
        let capability = vector_capability();

        assert_eq!(capability.to_uri(), VECTOR_URI);
        assert_eq!(decode_uri(VECTOR_URI), hex(VECTOR_HEX));
        assert_eq!(
            capability.context().as_bytes(),
            &hex_array("713154ea822f1030724f708448988867")
        );
        assert_eq!(
            capability.minter_to_joiner_key().as_bytes(),
            &hex_array("1b1a5eeccd41401b61646e87c7fbf3d7f04d0d4d0f7e89430795c5b89cd5c730")
        );
        assert_eq!(
            capability.joiner_to_minter_key().as_bytes(),
            &hex_array("72334cf7592bfd8b76717599f1ee5b471c36bd4f3995782f10eae74ed638e7bb")
        );
    }

    #[test]
    fn canonical_round_trip_has_stable_equality_and_serialisation() {
        let parsed = Capability::parse(VECTOR_URI).unwrap();

        assert_eq!(parsed, vector_capability());
        assert_eq!(parsed.to_uri(), VECTOR_URI);
        assert_eq!(Capability::parse(&parsed.to_uri()).unwrap(), parsed);
    }

    #[test]
    fn mint_sorts_and_deduplicates_before_applying_bounds() {
        let first = endpoint([10, 0, 0, 1], 8000);
        let second = endpoint([10, 0, 0, 1], 9000);
        let third = endpoint([10, 0, 0, 2], 8000);
        let capability = Capability::mint_test([third, second, first, third, first]).unwrap();

        assert_eq!(capability.endpoints(), &[first, second, third]);
        assert!(Capability::mint_test(std::iter::empty()).is_err());
        let seventeen = (1..=17).map(|last| endpoint([10, 0, 0, last], 9000));
        assert!(Capability::mint_test(seventeen).is_err());
        assert!(Capability::mint_test(std::iter::repeat_n(first, 17)).is_ok());
    }

    #[test]
    fn parser_rejects_prefix_version_bounds_and_noncanonical_base64() {
        assert!(Capability::parse("https://join/example").is_err());
        assert!(Capability::parse("resonance://join/").is_err());
        assert!(Capability::parse(&format!("{VECTOR_URI}=")).is_err());
        assert!(Capability::parse(&VECTOR_URI.replace('_', "/")).is_err());
        assert!(Capability::parse("resonance://join/***").is_err());
        assert!(Capability::parse(&format!("{}x", &VECTOR_URI[..VECTOR_URI.len() - 1])).is_err());

        let mut payload = decode_uri(VECTOR_URI);
        payload[0] = 1;
        assert!(matches!(
            Capability::parse(&uri(&payload)),
            Err(CapabilityError::UnknownVersion)
        ));
        payload[0] = 2;
        payload[1] = 0;
        assert!(Capability::parse(&uri(&payload)).is_err());
        payload[1] = 17;
        assert!(Capability::parse(&uri(&payload)).is_err());
        assert!(
            Capability::parse(&format!("resonance://join/{}", "A".repeat(MAX_URI_LEN))).is_err()
        );
    }

    #[test]
    fn parser_rejects_shape_count_mismatch_and_trailing_bytes() {
        let mut payload = decode_uri(VECTOR_URI);
        payload.pop();
        assert!(Capability::parse(&uri(&payload)).is_err());

        let mut payload = decode_uri(VECTOR_URI);
        payload[1] = 1;
        assert!(Capability::parse(&uri(&payload)).is_err());

        let mut payload = decode_uri(VECTOR_URI);
        payload.push(0);
        assert!(Capability::parse(&uri(&payload)).is_err());
    }

    #[test]
    fn parser_rejects_zero_ports_unsorted_and_duplicate_endpoints() {
        let secret = [7; 32];
        assert!(Capability::parse(&uri(&payload(&[endpoint([10, 0, 0, 1], 0)], secret))).is_err());
        assert!(
            Capability::parse(&uri(&payload(
                &[endpoint([10, 0, 0, 2], 1), endpoint([10, 0, 0, 1], 1)],
                secret,
            )))
            .is_err()
        );
        let duplicate = endpoint([10, 0, 0, 1], 1);
        assert!(Capability::parse(&uri(&payload(&[duplicate, duplicate], secret))).is_err());
    }

    #[test]
    fn mint_and_parse_reject_invalid_address_classes() {
        for address in [
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [224, 0, 0, 1],
            [239, 255, 255, 255],
            [169, 254, 1, 1],
        ] {
            let endpoint = endpoint(address, 9000);
            assert!(
                Capability::mint_test([endpoint]).is_err(),
                "minted {address:?}"
            );
            assert!(
                Capability::parse(&uri(&payload(&[endpoint], [9; 32]))).is_err(),
                "parsed {address:?}"
            );
        }
        assert!(Capability::mint_test([endpoint([127, 0, 0, 1], 9000)]).is_ok());
        assert!(Capability::mint_test([endpoint([192, 168, 1, 1], 9000)]).is_ok());
    }

    #[test]
    fn decoded_and_uri_bounds_are_exact() {
        let minimum =
            Capability::with_secret(vec![endpoint([10, 0, 0, 1], 1)], test_media(), [1; 32])
                .unwrap();
        assert_eq!(decode_uri(&minimum.to_uri()).len(), 80);

        let endpoints = (1..=16).map(|last| endpoint([10, 0, 0, last], 65535));
        let hosts = (1..=8).map(|last| endpoint([10, 0, 1, last], 65535));
        let public = Some(endpoint([203, 0, 113, 1], 65535));
        let media = PeerMedia::new(hosts.collect(), public, [3; 32]).unwrap();
        let maximum = Capability::with_secret(endpoints.collect(), media, [2; 32]).unwrap();
        assert_eq!(decode_uri(&maximum.to_uri()).len(), 218);
        assert_eq!(maximum.to_uri().len(), 308);
        assert_eq!(MAX_URI_LEN, 308);
        assert_eq!(Capability::parse(&maximum.to_uri()).unwrap(), maximum);
    }

    #[test]
    fn random_mint_produces_a_complete_parseable_secret_payload() {
        let capability = Capability::mint_test([endpoint([127, 0, 0, 1], 9000)]).unwrap();
        let encoded = capability.to_uri();

        assert_eq!(decode_uri(&encoded).len(), 80);
        assert_eq!(Capability::parse(&encoded).unwrap(), capability);
    }

    #[test]
    fn secret_bearing_debug_display_and_errors_are_redacted() {
        let capability = vector_capability();
        let uri = capability.to_uri();
        for rendered in [format!("{capability:?}"), format!("{capability}")] {
            assert!(rendered.contains("redacted"));
            assert!(!rendered.contains(&uri));
            assert!(!rendered.contains("0001020304050607"));
        }
        for rendered in [
            format!("{:?}", capability.context()),
            format!("{:?}", capability.minter_to_joiner_key()),
            format!("{:?}", capability.joiner_to_minter_key()),
        ] {
            assert!(rendered.contains("redacted"));
        }

        let input = "resonance://join/not-a-secret==";
        let error = Capability::parse(input).unwrap_err();
        for rendered in [format!("{error:?}"), error.to_string()] {
            assert!(!rendered.contains(input));
            assert!(!rendered.contains("not-a-secret"));
        }
    }

    #[test]
    fn replacement_is_exact_atomic_and_owner_only() {
        let fixture = Fixture::new();
        let destination = fixture.path().join("link");
        fs::write(&destination, b"old").unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o644)).unwrap();
        let capability = vector_capability();

        capability.replace_file(&destination).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), VECTOR_URI.as_bytes());
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 1);
    }

    #[test]
    fn replacement_stays_in_the_opened_directory_when_its_path_is_renamed() {
        let fixture = Fixture::new();
        let original = fixture.path().to_owned();
        let moved = original.with_extension("moved");
        let destination = original.join("link");

        vector_capability()
            .replace_file_with_hook(&destination, || {
                fs::rename(&original, &moved).unwrap();
                fs::create_dir(&original).unwrap();
            })
            .unwrap();

        let temporary_count = fs::read_dir(&moved)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(temporary_count, 0);
        assert_eq!(fs::read(moved.join("link")).unwrap(), VECTOR_URI.as_bytes());
        assert!(fs::read_dir(&original).unwrap().next().is_none());

        fs::remove_dir(&original).unwrap();
        fs::rename(&moved, &original).unwrap();
    }

    #[test]
    fn replacement_refuses_a_destination_symlink_without_changing_its_target() {
        let fixture = Fixture::new();
        let target = fixture.path().join("target");
        let destination = fixture.path().join("link");
        fs::write(&target, b"target bytes").unwrap();
        symlink(&target, &destination).unwrap();

        let error = vector_capability().replace_file(&destination).unwrap_err();

        assert!(matches!(&error, FileError::DestinationNotRegular));
        for rendered in [format!("{error:?}"), error.to_string()] {
            assert!(!rendered.contains(VECTOR_URI));
            assert!(!rendered.contains(destination.to_str().unwrap()));
        }
        assert_eq!(fs::read(&target).unwrap(), b"target bytes");
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 2);
    }

    #[test]
    fn cleanup_removes_only_the_exact_owned_regular_file() {
        let fixture = Fixture::new();
        let destination = fixture.path().join("link");
        let capability = vector_capability();

        assert_eq!(
            capability.cleanup_file(&destination).unwrap(),
            Cleanup::Missing
        );
        capability.replace_file(&destination).unwrap();
        fs::write(&destination, b"changed").unwrap();
        assert_eq!(
            capability.cleanup_file(&destination).unwrap(),
            Cleanup::NotOwned
        );
        assert_eq!(fs::read(&destination).unwrap(), b"changed");

        capability.replace_file(&destination).unwrap();
        assert_eq!(
            capability.cleanup_file(&destination).unwrap(),
            Cleanup::Removed
        );
        assert!(!destination.exists());
        assert_eq!(
            capability.cleanup_file(&destination).unwrap(),
            Cleanup::Missing
        );
    }

    #[test]
    fn cleanup_never_follows_a_destination_swapped_to_a_symlink() {
        let fixture = Fixture::new();
        let target = fixture.path().join("target");
        let destination = fixture.path().join("link");
        fs::create_dir(&target).unwrap();
        vector_capability().replace_file(&destination).unwrap();

        let cleanup = vector_capability()
            .cleanup_file_with_hooks(
                &destination,
                |name| {
                    let current = fixture.path().join(name);
                    fs::remove_file(&current).unwrap();
                    symlink(&target, current).unwrap();
                },
                |_| {},
            )
            .unwrap();

        assert_eq!(cleanup, Cleanup::NotOwned);
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target.is_dir());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    fn cleanup_does_not_delete_a_quarantine_replacement() {
        let fixture = Fixture::new();
        let destination = fixture.path().join("link");
        let saved = fixture.path().join("saved");
        vector_capability().replace_file(&destination).unwrap();

        let cleanup = vector_capability()
            .cleanup_file_with_hooks(
                &destination,
                |_| {},
                |name| {
                    let quarantine = fixture.path().join(name);
                    fs::rename(&quarantine, &saved).unwrap();
                    fs::write(quarantine, b"replacement").unwrap();
                },
            )
            .unwrap();

        assert_eq!(cleanup, Cleanup::NotOwned);
        assert_eq!(fs::read(&destination).unwrap(), b"replacement");
        assert_eq!(fs::read(&saved).unwrap(), VECTOR_URI.as_bytes());
    }

    #[test]
    fn cleanup_does_not_overwrite_a_concurrent_destination_when_restoring() {
        let fixture = Fixture::new();
        let destination = fixture.path().join("link");
        let saved = fixture.path().join("saved");
        vector_capability().replace_file(&destination).unwrap();

        let error = vector_capability()
            .cleanup_file_with_hooks(
                &destination,
                |_| {},
                |name| {
                    let quarantine = fixture.path().join(name);
                    fs::rename(&quarantine, &saved).unwrap();
                    fs::write(&quarantine, b"replacement").unwrap();
                    fs::write(&destination, b"concurrent").unwrap();
                },
            )
            .unwrap_err();

        assert_eq!(fs::read(&destination).unwrap(), b"concurrent");
        assert_eq!(fs::read(&saved).unwrap(), VECTOR_URI.as_bytes());
        let quarantines: Vec<_> = fs::read_dir(fixture.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".quarantine"))
            .collect();
        assert_eq!(quarantines.len(), 1);
        assert_eq!(fs::read(quarantines[0].path()).unwrap(), b"replacement");
        for rendered in [format!("{error:?}"), error.to_string()] {
            assert!(!rendered.contains(VECTOR_URI));
            assert!(!rendered.contains(destination.to_str().unwrap()));
        }
    }

    #[test]
    fn cleanup_leaves_symlinks_and_their_targets_untouched() {
        let fixture = Fixture::new();
        let target = fixture.path().join("target");
        let destination = fixture.path().join("link");
        fs::write(&target, VECTOR_URI).unwrap();
        symlink(&target, &destination).unwrap();

        assert_eq!(
            vector_capability().cleanup_file(&destination).unwrap(),
            Cleanup::NotOwned
        );
        assert_eq!(fs::read(&target).unwrap(), VECTOR_URI.as_bytes());
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    fn vector_capability() -> Capability {
        Capability::with_secret(
            vec![
                endpoint([127, 0, 0, 1], 7001),
                endpoint([192, 168, 1, 2], 65535),
            ],
            PeerMedia::new(
                vec![endpoint([192, 168, 1, 2], 6000)],
                Some(endpoint([203, 0, 113, 5], 6001)),
                std::array::from_fn(|index| 0x20 + index as u8),
            )
            .unwrap(),
            std::array::from_fn(|index| index as u8),
        )
        .unwrap()
    }

    fn endpoint(address: [u8; 4], port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::from(address), port)
    }

    fn payload(endpoints: &[SocketAddrV4], secret: [u8; 32]) -> Vec<u8> {
        let mut bytes = vec![VERSION, endpoints.len() as u8];
        for endpoint in endpoints {
            bytes.extend_from_slice(&endpoint.ip().octets());
            bytes.extend_from_slice(&endpoint.port().to_be_bytes());
        }
        test_media().encode_into(&mut bytes);
        bytes.extend_from_slice(&secret);
        bytes
    }

    fn uri(payload: &[u8]) -> String {
        format!("resonance://join/{}", URL_SAFE_NO_PAD.encode(payload))
    }

    fn decode_uri(uri: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD
            .decode(uri.strip_prefix("resonance://join/").unwrap())
            .unwrap()
    }

    fn hex(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let pair = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(pair, 16).unwrap()
            })
            .collect()
    }

    fn hex_array<const N: usize>(value: &str) -> [u8; N] {
        hex(value).try_into().unwrap()
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "resonance-capability-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
