use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snow::{Builder, params::NoiseParams};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    sync::Mutex,
};

/// Noise caps every handshake and transport message at 65,535 bytes.
const MAX_NOISE_PACKET_BYTES: usize = 65_535;
const NOISE_TAG_BYTES: usize = 16;
const LENGTH_PREFIX_BYTES: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("noise error: {0}")]
    Noise(#[from] snow::Error),
    #[error("invalid key length: expected 32 bytes, got {0}")]
    InvalidKeyLength(usize),
    #[error("hex decode error: {0}")]
    Hex(#[from] hex::FromHexError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("toml decode error: {0}")]
    TomlDecode(#[from] toml::de::Error),
    #[error("toml encode error: {0}")]
    TomlEncode(#[from] toml::ser::Error),
    #[error("noise packet too large: {0} bytes")]
    PacketTooLarge(u32),
    #[error("peer fingerprint mismatch: expected {expected}, got {actual}")]
    FingerprintMismatch { expected: String, actual: String },
    /// The new file replaced the old one, but syncing its directory failed,
    /// so the rename may not survive a crash. The file holds the **new**
    /// contents and will probably load on restart.
    #[error("saved, but durability is unconfirmed: {0}")]
    ReplacedUnsynced(std::io::Error),
}

impl CryptoError {
    /// Whether a failed save still left the new contents in place.
    pub fn file_replaced(&self) -> bool {
        matches!(self, Self::ReplacedUnsynced(_))
    }
}

pub type Result<T> = std::result::Result<T, CryptoError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityKey {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

impl IdentityKey {
    pub fn generate() -> Result<Self> {
        let keypair = Builder::new(noise_params()?).generate_keypair()?;
        Ok(Self {
            private: vec_to_key(keypair.private)?,
            public: vec_to_key(keypair.public)?,
        })
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public)
    }

    pub async fn load_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        match tokio::fs::read_to_string(path).await {
            Ok(text) => IdentityFile::decode(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let key = Self::generate()?;
                key.save(path).await?;
                Ok(key)
            }
            Err(err) => Err(CryptoError::Io(err)),
        }
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let file = IdentityFile {
            private_key_hex: hex::encode(self.private),
            public_key_hex: hex::encode(self.public),
        };
        write_atomic(path.as_ref(), toml::to_string_pretty(&file)?, true).await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IdentityFile {
    private_key_hex: String,
    public_key_hex: String,
}

impl IdentityFile {
    fn decode(text: &str) -> Result<IdentityKey> {
        let file: Self = toml::from_str(text)?;
        Ok(IdentityKey {
            private: vec_to_key(hex::decode(file.private_key_hex)?)?,
            public: vec_to_key(hex::decode(file.public_key_hex)?)?,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PinStore {
    /// PC peers, keyed by device name.
    #[serde(default)]
    pub peers: BTreeMap<String, PinnedPeer>,
    /// Phones, keyed by device name. Kept apart from PC peers so a phone can
    /// never take a PC's place (or the reverse) by choosing its name. Omitted
    /// when empty, so pin files without phones are unchanged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phones: BTreeMap<String, PinnedPhone>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedPeer {
    pub fingerprint: String,
    /// Grants for this computer, as strings (see [`PinnedPhone::extra_features`]
    /// for why). The first is [`GRANT_FILES`].
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub features: BTreeSet<String>,
}

impl PinnedPeer {
    pub fn new(fingerprint: impl Into<String>) -> Self {
        Self {
            fingerprint: fingerprint.into(),
            features: BTreeSet::new(),
        }
    }

    pub fn allows(&self, grant: &str) -> bool {
        self.features.contains(grant)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedPhone {
    pub fingerprint: String,
    #[serde(default = "PhoneFeature::legacy")]
    pub allowed_features: BTreeSet<PhoneFeature>,
    /// Grants added after [`PhoneFeature`] shipped. `allowed_features` is a
    /// closed enum, so an older binary that met a new variant there would
    /// fail to load the whole pin store; strings here are ignored by older
    /// binaries instead, and unknown values are kept but grant nothing.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub extra_features: BTreeSet<String>,
}

/// Media remote: see and control the computer's media players.
pub const GRANT_MEDIA: &str = "media";
/// File transfer.
pub const GRANT_FILES: &str = "files";
/// The string grants a phone may hold. Others are kept but grant nothing.
pub const PHONE_GRANTS: [&str; 2] = [GRANT_MEDIA, GRANT_FILES];
/// The string grants a computer pin may hold.
pub const PEER_GRANTS: [&str; 1] = [GRANT_FILES];

impl PinnedPhone {
    pub fn new(
        fingerprint: impl Into<String>,
        allowed_features: BTreeSet<PhoneFeature>,
        extra_features: BTreeSet<String>,
    ) -> Self {
        Self {
            fingerprint: fingerprint.into(),
            allowed_features,
            extra_features,
        }
    }

    /// What a newly paired phone gets: everything.
    pub fn new_pairing(fingerprint: impl Into<String>) -> Self {
        Self::new(
            fingerprint,
            PhoneFeature::all(),
            PHONE_GRANTS.iter().map(|grant| grant.to_string()).collect(),
        )
    }

    pub fn allows(&self, grant: &str) -> bool {
        self.extra_features.contains(grant)
    }

    /// Every grant this phone holds, by name: the enum's lowercase names
    /// followed by the known string grants. Unknown strings are left out.
    pub fn grant_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .allowed_features
            .iter()
            .map(|feature| feature.name().to_string())
            .collect();
        names.extend(
            PHONE_GRANTS
                .iter()
                .filter(|grant| self.allows(grant))
                .map(|grant| grant.to_string()),
        );
        names
    }
}

/// What a paired phone may use. Enforced by the receiver in both directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PhoneFeature {
    /// Window identity/geometry only; separate from input or screen capture.
    WindowFocus,
    RemoteView,
    RemoteInput,
    Clipboard,
    Notifications,
    Audio,
}

impl PhoneFeature {
    /// Preserve the grants of phone pins written before focused-window support.
    pub fn legacy() -> BTreeSet<Self> {
        BTreeSet::from([Self::Clipboard, Self::Notifications, Self::Audio])
    }

    pub fn all() -> BTreeSet<Self> {
        let mut features = Self::legacy();
        features.insert(Self::WindowFocus);
        features.insert(Self::RemoteView);
        features.insert(Self::RemoteInput);
        features
    }

    /// The name used in pin files.
    pub fn name(self) -> &'static str {
        match self {
            Self::WindowFocus => "windowfocus",
            Self::RemoteView => "remoteview",
            Self::RemoteInput => "remoteinput",
            Self::Clipboard => "clipboard",
            Self::Notifications => "notifications",
            Self::Audio => "audio",
        }
    }
}

impl PinStore {
    pub async fn load_or_default(path: impl AsRef<Path>) -> Result<Self> {
        match tokio::fs::read_to_string(path).await {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(CryptoError::Io(err)),
        }
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        write_atomic(path.as_ref(), toml::to_string_pretty(self)?, false).await
    }

    /// [`Self::save`], failing at `fault` instead of completing. For tests of
    /// save-failure handling.
    #[doc(hidden)]
    pub async fn save_with_fault(&self, path: impl AsRef<Path>, fault: SaveFault) -> Result<()> {
        let path = path.as_ref().to_path_buf();
        let contents = toml::to_string_pretty(self)?;
        tokio::task::spawn_blocking(move || {
            write_atomic_with(&path, false, Some(fault), |file| {
                file.write_all(contents.as_bytes())
            })
        })
        .await
        .map_err(|err| CryptoError::Io(std::io::Error::other(err)))?
    }

    pub fn status(&self, peer: &str, fingerprint: &str) -> PinStatus {
        match self.peers.get(peer) {
            Some(pinned) if pinned.fingerprint == fingerprint => PinStatus::Trusted,
            Some(pinned) => PinStatus::Changed {
                expected: pinned.fingerprint.clone(),
            },
            None => PinStatus::Unknown,
        }
    }

    /// Pins a computer. Re-pinning the same key keeps its grants; a new key
    /// starts with none.
    pub fn pin(&mut self, peer: impl Into<String>, fingerprint: impl Into<String>) {
        let peer = peer.into();
        let fingerprint = fingerprint.into();
        let features = self
            .peers
            .get(&peer)
            .filter(|pinned| pinned.fingerprint == fingerprint)
            .map(|pinned| pinned.features.clone())
            .unwrap_or_default();
        self.peers.insert(
            peer,
            PinnedPeer {
                fingerprint,
                features,
            },
        );
    }

    pub fn phone_status(&self, phone: &str, fingerprint: &str) -> PinStatus {
        match self.phones.get(phone) {
            Some(pinned) if pinned.fingerprint == fingerprint => PinStatus::Trusted,
            Some(pinned) => PinStatus::Changed {
                expected: pinned.fingerprint.clone(),
            },
            None => PinStatus::Unknown,
        }
    }

    pub fn phone(&self, phone: &str) -> Option<&PinnedPhone> {
        self.phones.get(phone)
    }

    pub fn pin_phone(&mut self, phone: impl Into<String>, pinned: PinnedPhone) {
        self.phones.insert(phone.into(), pinned);
    }

    /// The phone pinned with this key, and its name.
    pub fn phone_by_fingerprint(&self, fingerprint: &str) -> Option<(&str, &PinnedPhone)> {
        self.phones
            .iter()
            .find(|(_, pinned)| pinned.fingerprint == fingerprint)
            .map(|(name, pinned)| (name.as_str(), pinned))
    }

    /// The computer pinned with this key, and its name.
    pub fn peer_by_fingerprint(&self, fingerprint: &str) -> Option<(&str, &PinnedPeer)> {
        self.peers
            .iter()
            .find(|(_, pinned)| pinned.fingerprint == fingerprint)
            .map(|(name, pinned)| (name.as_str(), pinned))
    }

    pub fn remove_phone(&mut self, phone: &str) -> Option<PinnedPhone> {
        self.phones.remove(phone)
    }

    /// Whether this key is pinned for a PC peer, under any name.
    pub fn is_pc_key(&self, fingerprint: &str) -> bool {
        self.peers
            .values()
            .any(|pinned| pinned.fingerprint == fingerprint)
    }

    /// Whether this key is pinned for a phone, under any name.
    pub fn is_phone_key(&self, fingerprint: &str) -> bool {
        self.phones
            .values()
            .any(|pinned| pinned.fingerprint == fingerprint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinStatus {
    Trusted,
    Unknown,
    Changed { expected: String },
}

impl PinStatus {
    pub fn is_trusted(&self) -> bool {
        matches!(self, Self::Trusted)
    }
}

pub fn fingerprint(public_key: &[u8]) -> String {
    let digest = Sha256::digest(public_key);
    let hex = hex::encode(digest);
    format!(
        "{}:{}:{}:{}",
        &hex[0..8],
        &hex[8..16],
        &hex[16..24],
        &hex[24..32]
    )
}

pub fn pairing_code(first_fingerprint: &str, second_fingerprint: &str) -> String {
    let (first, second) = if first_fingerprint <= second_fingerprint {
        (first_fingerprint, second_fingerprint)
    } else {
        (second_fingerprint, first_fingerprint)
    };
    let digest = Sha256::digest(format!("edge-kvm-pairing-v1\0{first}\0{second}").as_bytes());
    let value = u32::from_be_bytes(
        digest[0..4]
            .try_into()
            .expect("SHA-256 prefix is four bytes"),
    ) % 1_000_000;
    format!("{value:06}")
}

pub fn noise_params() -> Result<NoiseParams> {
    "Noise_XX_25519_ChaChaPoly_BLAKE2s"
        .parse()
        .map_err(CryptoError::Noise)
}

pub fn noise_builder(identity: &IdentityKey) -> Result<Builder<'_>> {
    Ok(Builder::new(noise_params()?).local_private_key(&identity.private))
}

pub struct NoiseSession<S> {
    io: S,
    transport: snow::TransportState,
    scratch: Vec<u8>,
}

impl<S> NoiseSession<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub async fn write_packet(&mut self, plaintext: &[u8]) -> Result<()> {
        seal_packet(&mut self.transport, plaintext, &mut self.scratch)?;
        write_sealed(&mut self.io, &self.scratch).await
    }

    pub async fn read_packet(&mut self) -> Result<Vec<u8>> {
        let encrypted = read_packet(&mut self.io).await?;
        let mut plaintext = vec![0; encrypted.len()];
        let len = self.transport.read_message(&encrypted, &mut plaintext)?;
        plaintext.truncate(len);
        Ok(plaintext)
    }

    pub fn into_inner(self) -> S {
        self.io
    }

    pub fn get_ref(&self) -> &S {
        &self.io
    }

    pub fn split(self) -> (NoiseReader<ReadHalf<S>>, NoiseWriter<WriteHalf<S>>) {
        let (reader, writer) = tokio::io::split(self.io);
        let transport = Arc::new(Mutex::new(self.transport));
        (
            NoiseReader {
                io: reader,
                transport: transport.clone(),
            },
            NoiseWriter {
                io: writer,
                transport,
                scratch: self.scratch,
            },
        )
    }
}

pub struct NoiseReader<R> {
    io: R,
    transport: Arc<Mutex<snow::TransportState>>,
}

impl<R> NoiseReader<R>
where
    R: AsyncRead + Unpin,
{
    pub async fn read_packet(&mut self) -> Result<Vec<u8>> {
        let encrypted = read_packet(&mut self.io).await?;
        let mut plaintext = vec![0; encrypted.len()];
        let len = {
            let mut transport = self.transport.lock().await;
            transport.read_message(&encrypted, &mut plaintext)?
        };
        plaintext.truncate(len);
        Ok(plaintext)
    }
}

pub struct NoiseWriter<W> {
    io: W,
    transport: Arc<Mutex<snow::TransportState>>,
    scratch: Vec<u8>,
}

impl<W> NoiseWriter<W>
where
    W: AsyncWrite + Unpin,
{
    pub async fn write_packet(&mut self, plaintext: &[u8]) -> Result<()> {
        {
            let mut transport = self.transport.lock().await;
            seal_packet(&mut transport, plaintext, &mut self.scratch)?;
        }
        write_sealed(&mut self.io, &self.scratch).await
    }
}

pub async fn initiate_noise_session<S>(
    mut io: S,
    identity: &IdentityKey,
    expected_peer_fingerprint: Option<&str>,
) -> Result<(NoiseSession<S>, String)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut noise = noise_builder(identity)?.build_initiator()?;
    let mut out = vec![0; 65_535];

    let len = noise.write_message(&[], &mut out)?;
    write_packet(&mut io, &out[..len]).await?;

    let message = read_packet(&mut io).await?;
    let mut payload = vec![0; 65_535];
    noise.read_message(&message, &mut payload)?;

    let len = noise.write_message(&[], &mut out)?;
    write_packet(&mut io, &out[..len]).await?;

    let remote_fingerprint = remote_static_fingerprint(&noise)?;
    if let Some(expected) = expected_peer_fingerprint
        && !expected.is_empty()
        && expected != remote_fingerprint
    {
        return Err(CryptoError::FingerprintMismatch {
            expected: expected.to_string(),
            actual: remote_fingerprint,
        });
    }

    Ok((
        NoiseSession {
            io,
            transport: noise.into_transport_mode()?,
            scratch: Vec::new(),
        },
        remote_fingerprint,
    ))
}

pub async fn accept_noise_session<S>(
    mut io: S,
    identity: &IdentityKey,
) -> Result<(NoiseSession<S>, String)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut noise = noise_builder(identity)?.build_responder()?;
    let mut payload = vec![0; 65_535];
    let mut out = vec![0; 65_535];

    let message = read_packet(&mut io).await?;
    noise.read_message(&message, &mut payload)?;

    let len = noise.write_message(&[], &mut out)?;
    write_packet(&mut io, &out[..len]).await?;

    let message = read_packet(&mut io).await?;
    noise.read_message(&message, &mut payload)?;

    let remote_fingerprint = remote_static_fingerprint(&noise)?;
    Ok((
        NoiseSession {
            io,
            transport: noise.into_transport_mode()?,
            scratch: Vec::new(),
        },
        remote_fingerprint,
    ))
}

fn packet_too_large(len: usize) -> CryptoError {
    CryptoError::PacketTooLarge(u32::try_from(len).unwrap_or(u32::MAX))
}

/// Encrypts `plaintext` into `out` as a complete length-prefixed packet.
///
/// The size check runs before encryption, so an oversized message is rejected
/// without consuming a transport nonce and the session stays usable.
fn seal_packet(
    transport: &mut snow::TransportState,
    plaintext: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let sealed_len = plaintext.len() + NOISE_TAG_BYTES;
    if sealed_len > MAX_NOISE_PACKET_BYTES {
        return Err(packet_too_large(sealed_len));
    }
    out.clear();
    out.resize(LENGTH_PREFIX_BYTES + sealed_len, 0);
    let len = transport.write_message(plaintext, &mut out[LENGTH_PREFIX_BYTES..])?;
    out.truncate(LENGTH_PREFIX_BYTES + len);
    out[..LENGTH_PREFIX_BYTES].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(())
}

/// Writes an already length-prefixed packet with a single buffered write.
async fn write_sealed<W>(writer: &mut W, packet: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(packet).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_packet<W>(writer: &mut W, payload: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_NOISE_PACKET_BYTES {
        return Err(packet_too_large(payload.len()));
    }
    let mut packet = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    packet.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    packet.extend_from_slice(payload);
    write_sealed(writer, &packet).await
}

async fn read_packet<R>(reader: &mut R) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let len = reader.read_u32().await?;
    if len as usize > MAX_NOISE_PACKET_BYTES {
        return Err(CryptoError::PacketTooLarge(len));
    }
    let mut payload = vec![0; len as usize];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

fn remote_static_fingerprint(noise: &snow::HandshakeState) -> Result<String> {
    let remote = noise
        .get_remote_static()
        .ok_or(CryptoError::InvalidKeyLength(0))?;
    Ok(fingerprint(remote))
}

/// Replaces `path` with `contents` so that a crash or failed write at any
/// point leaves either the previous file or the new one, never a mix: write a
/// temporary file beside it, sync it, then rename it over the original.
/// `private` restricts the file to its owner on Unix.
async fn write_atomic(path: &Path, contents: String, private: bool) -> Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        write_atomic_with(&path, private, None, |file| {
            file.write_all(contents.as_bytes())
        })
    })
    .await
    .map_err(|err| CryptoError::Io(std::io::Error::other(err)))?
}

/// Where [`PinStore::save_with_fault`] fails.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveFault {
    /// Before the rename: the old file is untouched.
    BeforeRename,
    /// After the rename, at the directory sync.
    DirectorySync,
}

fn write_atomic_with(
    path: &Path,
    private: bool,
    fault: Option<SaveFault>,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
    ));

    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options.open(&temp)?;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        if fault == Some(SaveFault::BeforeRename) {
            return Err(std::io::Error::other("injected failure before rename"));
        }
        std::fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(CryptoError::Io(error));
    }
    // Persist the rename itself; Windows has no directory handles to sync.
    // From here on the file holds the new contents, whatever happens.
    let synced = (|| {
        if fault == Some(SaveFault::DirectorySync) {
            return Err(std::io::Error::other("injected directory sync failure"));
        }
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    synced.map_err(CryptoError::ReplacedUnsynced)
}

fn vec_to_key(bytes: Vec<u8>) -> Result<[u8; 32]> {
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| CryptoError::InvalidKeyLength(len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_is_symmetric_and_six_digits() {
        let code = pairing_code("aa:bb", "cc:dd");
        assert_eq!(code, pairing_code("cc:dd", "aa:bb"));
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|byte| byte.is_ascii_digit()));
        assert_ne!(code, pairing_code("aa:bb", "ee:ff"));
    }

    #[test]
    fn pin_status_does_not_mutate_until_confirmed() {
        let mut store = PinStore::default();
        assert_eq!(store.status("controller", "new"), PinStatus::Unknown);
        store.pin("controller", "old");
        assert_eq!(
            store.status("controller", "new"),
            PinStatus::Changed {
                expected: "old".to_string()
            }
        );
        assert_eq!(store.status("controller", "old"), PinStatus::Trusted);
    }

    #[tokio::test]
    async fn identity_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.toml");

        let first = IdentityKey::load_or_create(&path).await.unwrap();
        let second = IdentityKey::load_or_create(&path).await.unwrap();

        assert_eq!(first, second);
        assert_eq!(first.fingerprint(), second.fingerprint());
    }

    #[tokio::test]
    async fn pin_files_without_phones_load_and_save_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let legacy = "[peers.\"Main PC\"]\nfingerprint = \"aa:bb\"\n";
        std::fs::write(&path, legacy).unwrap();

        let store = PinStore::load_or_default(&path).await.unwrap();
        assert_eq!(store.status("Main PC", "aa:bb"), PinStatus::Trusted);
        assert!(store.phones.is_empty());
        store.save(&path).await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
    }

    #[tokio::test]
    async fn phone_pins_round_trip_apart_from_pc_pins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut store = PinStore::default();
        store.pin("Pixel", "pc-key");
        store.pin_phone(
            "Pixel",
            PinnedPhone::new(
                "phone-key",
                BTreeSet::from([PhoneFeature::Clipboard]),
                BTreeSet::new(),
            ),
        );
        store.save(&path).await.unwrap();

        let loaded = PinStore::load_or_default(&path).await.unwrap();
        assert_eq!(loaded.status("Pixel", "pc-key"), PinStatus::Trusted);
        assert_eq!(
            loaded.phone_status("Pixel", "phone-key"),
            PinStatus::Trusted
        );
        assert_eq!(
            loaded.phone_status("Pixel", "pc-key"),
            PinStatus::Changed {
                expected: "phone-key".to_string()
            }
        );
        assert_eq!(
            loaded.phone("Pixel").unwrap().allowed_features,
            BTreeSet::from([PhoneFeature::Clipboard])
        );
        assert!(loaded.is_pc_key("pc-key") && !loaded.is_pc_key("phone-key"));
        assert!(loaded.is_phone_key("phone-key") && !loaded.is_phone_key("pc-key"));
    }

    #[test]
    fn legacy_phone_pins_do_not_gain_window_focus() {
        let store: PinStore =
            toml::from_str("[phones.Pixel]\nfingerprint = \"phone-key\"\n").unwrap();
        assert_eq!(
            store.phone("Pixel").unwrap().allowed_features,
            PhoneFeature::legacy()
        );
    }

    #[tokio::test]
    async fn pin_store_save_replaces_file_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut store = PinStore::default();
        store.pin("windows", "first");
        store.save(&path).await.unwrap();
        store.pin("windows", "second");
        store.save(&path).await.unwrap();

        let loaded = PinStore::load_or_default(&path).await.unwrap();
        assert_eq!(loaded.status("windows", "second"), PinStatus::Trusted);
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "only pins.toml should remain");
    }

    #[tokio::test]
    async fn interrupted_save_leaves_previous_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut store = PinStore::default();
        store.pin("windows", "existing");
        store.save(&path).await.unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let result = write_atomic_with(&path, false, None, |file| {
            file.write_all(b"[peers.windo")?;
            Err(std::io::Error::other("simulated crash mid-write"))
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "the partial temp file should be removed");
        let loaded = PinStore::load_or_default(&path).await.unwrap();
        assert_eq!(loaded.status("windows", "existing"), PinStatus::Trusted);
    }

    /// The pin structs as the last release (before string grants) defined
    /// them, to check the downgrade contract without building that release.
    mod last_release {
        use std::collections::{BTreeMap, BTreeSet};

        use serde::{Deserialize, Serialize};

        use crate::PhoneFeature;

        #[derive(Debug, Serialize, Deserialize)]
        pub struct PinStore {
            #[serde(default)]
            pub peers: BTreeMap<String, PinnedPeer>,
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
            pub phones: BTreeMap<String, PinnedPhone>,
        }

        #[derive(Debug, Serialize, Deserialize)]
        pub struct PinnedPeer {
            pub fingerprint: String,
        }

        #[derive(Debug, Serialize, Deserialize)]
        pub struct PinnedPhone {
            pub fingerprint: String,
            #[serde(default = "PhoneFeature::legacy")]
            pub allowed_features: BTreeSet<PhoneFeature>,
        }
    }

    #[test]
    fn string_grants_round_trip_and_unknown_ones_are_kept_but_inert() {
        let mut store = PinStore::default();
        let mut phone = PinnedPhone::new_pairing("phone-key");
        phone.extra_features.insert("teleport".to_string());
        store.pin_phone("Pixel", phone);
        store.pin("Desk", "pc-key");
        store
            .peers
            .get_mut("Desk")
            .unwrap()
            .features
            .insert(GRANT_FILES.to_string());

        let text = toml::to_string_pretty(&store).unwrap();
        let loaded: PinStore = toml::from_str(&text).unwrap();
        let phone = loaded.phone("Pixel").unwrap();
        assert!(phone.allows(GRANT_MEDIA) && phone.allows(GRANT_FILES));
        assert!(phone.extra_features.contains("teleport"));
        assert!(!phone.grant_names().contains(&"teleport".to_string()));
        assert!(phone.grant_names().contains(&"clipboard".to_string()));
        assert!(loaded.peers["Desk"].allows(GRANT_FILES));
    }

    #[test]
    fn repinning_a_computer_keeps_grants_only_for_the_same_key() {
        let mut store = PinStore::default();
        store.pin("Desk", "first");
        store
            .peers
            .get_mut("Desk")
            .unwrap()
            .features
            .insert(GRANT_FILES.to_string());
        store.pin("Desk", "first");
        assert!(store.peers["Desk"].allows(GRANT_FILES));
        store.pin("Desk", "second");
        assert!(!store.peers["Desk"].allows(GRANT_FILES));
    }

    #[test]
    fn last_release_loads_new_pins_and_its_rewrite_drops_new_grants() {
        let mut store = PinStore::default();
        store.pin_phone("Pixel", PinnedPhone::new_pairing("phone-key"));
        store.pin("Desk", "pc-key");
        store
            .peers
            .get_mut("Desk")
            .unwrap()
            .features
            .insert(GRANT_FILES.to_string());
        let new_text = toml::to_string_pretty(&store).unwrap();

        // The old binary loads the new file and rewrites it.
        let old: last_release::PinStore = toml::from_str(&new_text).unwrap();
        assert_eq!(old.phones["Pixel"].allowed_features, PhoneFeature::all());
        let old_text = toml::to_string_pretty(&old).unwrap();

        // The new binary loads that rewrite: everything but the string
        // grants survives, so the downgrade failed closed.
        let reloaded: PinStore = toml::from_str(&old_text).unwrap();
        let phone = reloaded.phone("Pixel").unwrap();
        assert_eq!(phone.fingerprint, "phone-key");
        assert_eq!(phone.allowed_features, PhoneFeature::all());
        assert!(phone.extra_features.is_empty());
        assert_eq!(reloaded.peers["Desk"].fingerprint, "pc-key");
        assert!(reloaded.peers["Desk"].features.is_empty());
    }

    #[tokio::test]
    async fn save_faults_say_whether_the_file_was_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut store = PinStore::default();
        store.pin("Desk", "old");
        store.save(&path).await.unwrap();
        store.pin("Desk", "new");

        let before = store
            .save_with_fault(&path, SaveFault::BeforeRename)
            .await
            .unwrap_err();
        assert!(!before.file_replaced());
        let loaded = PinStore::load_or_default(&path).await.unwrap();
        assert_eq!(loaded.status("Desk", "old"), PinStatus::Trusted);

        let after = store
            .save_with_fault(&path, SaveFault::DirectorySync)
            .await
            .unwrap_err();
        assert!(after.file_replaced());
        let loaded = PinStore::load_or_default(&path).await.unwrap();
        assert_eq!(loaded.status("Desk", "new"), PinStatus::Trusted);
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "no temp files are left behind");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn identity_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.toml");
        IdentityKey::load_or_create(&path).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn noise_session_encrypts_packets() {
        let initiator_identity = IdentityKey::generate().unwrap();
        let responder_identity = IdentityKey::generate().unwrap();
        let expected_responder = responder_identity.fingerprint();
        let expected_initiator = initiator_identity.fingerprint();
        let expected_responder_for_task = expected_responder.clone();
        let (client, server) = tokio::io::duplex(4096);

        let initiator = tokio::spawn(async move {
            let (mut session, fingerprint) = initiate_noise_session(
                client,
                &initiator_identity,
                Some(&expected_responder_for_task),
            )
            .await
            .unwrap();
            session.write_packet(b"hello").await.unwrap();
            let reply = session.read_packet().await.unwrap();
            (fingerprint, reply)
        });

        let responder = tokio::spawn(async move {
            let (mut session, fingerprint) = accept_noise_session(server, &responder_identity)
                .await
                .unwrap();
            let message = session.read_packet().await.unwrap();
            session.write_packet(b"world").await.unwrap();
            (fingerprint, message)
        });

        let (initiator_peer, reply) = initiator.await.unwrap();
        let (responder_peer, message) = responder.await.unwrap();

        assert_eq!(initiator_peer, expected_responder);
        assert_eq!(responder_peer, expected_initiator);
        assert_eq!(message, b"hello");
        assert_eq!(reply, b"world");
    }

    #[tokio::test]
    async fn oversized_packet_is_rejected_without_breaking_the_session() {
        let initiator_identity = IdentityKey::generate().unwrap();
        let responder_identity = IdentityKey::generate().unwrap();
        let expected_responder = responder_identity.fingerprint();
        let (client, server) = tokio::io::duplex(1 << 20);

        let initiator = tokio::spawn(async move {
            let (session, _) =
                initiate_noise_session(client, &initiator_identity, Some(&expected_responder))
                    .await
                    .unwrap();
            let (_reader, mut writer) = session.split();
            let oversized = vec![0; MAX_NOISE_PACKET_BYTES];
            assert!(matches!(
                writer.write_packet(&oversized).await,
                Err(CryptoError::PacketTooLarge(_))
            ));
            let largest = vec![7; MAX_NOISE_PACKET_BYTES - NOISE_TAG_BYTES];
            writer.write_packet(&largest).await.unwrap();
            writer.write_packet(b"still in sync").await.unwrap();
        });

        let responder = tokio::spawn(async move {
            let (session, _) = accept_noise_session(server, &responder_identity)
                .await
                .unwrap();
            let (mut reader, _writer) = session.split();
            let largest = reader.read_packet().await.unwrap();
            let next = reader.read_packet().await.unwrap();
            (largest.len(), next)
        });

        initiator.await.unwrap();
        let (largest, next) = responder.await.unwrap();
        assert_eq!(largest, MAX_NOISE_PACKET_BYTES - NOISE_TAG_BYTES);
        assert_eq!(next, b"still in sync");
    }

    #[tokio::test]
    async fn split_noise_session_uses_the_same_duplex_transport_path_as_tcp() {
        let initiator_identity = IdentityKey::generate().unwrap();
        let responder_identity = IdentityKey::generate().unwrap();
        let expected_responder = responder_identity.fingerprint();
        let (client, server) = tokio::io::duplex(4096);

        let initiator = tokio::spawn(async move {
            let (session, _) =
                initiate_noise_session(client, &initiator_identity, Some(&expected_responder))
                    .await
                    .unwrap();
            let (mut reader, mut writer) = session.split();
            writer.write_packet(b"split hello").await.unwrap();
            reader.read_packet().await.unwrap()
        });

        let responder = tokio::spawn(async move {
            let (session, _) = accept_noise_session(server, &responder_identity)
                .await
                .unwrap();
            let (mut reader, mut writer) = session.split();
            let message = reader.read_packet().await.unwrap();
            writer.write_packet(b"split world").await.unwrap();
            message
        });

        assert_eq!(initiator.await.unwrap(), b"split world");
        assert_eq!(responder.await.unwrap(), b"split hello");
    }
}
