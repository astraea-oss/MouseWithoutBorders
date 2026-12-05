//! Artwork thumbnails: read what a player's art URL names, within limits,
//! and re-encode it as a small JPEG. Only the thumbnail ever leaves the
//! computer, never the path or other file bytes.
//!
//! Trust decision (see the media plan): a player may nominate any image file
//! the receiver can read; it reaches only the user's own phone, which holds the
//! `media` grant, and only as a re-encoded thumbnail.

use std::{
    collections::VecDeque,
    io::{Cursor, Read},
    sync::Arc,
};

use base64::Engine as _;
use image::{DynamicImage, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use sha2::{Digest, Sha256};

use crate::ArtSource;

/// Largest art file, or `data:` URI before decoding.
pub const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Largest decoded image, the same as the clipboard's.
pub const MAX_PIXELS: u64 = 16_777_216;
/// Longest thumbnail edge.
pub const THUMBNAIL_EDGE: u32 = 512;
/// Largest thumbnail.
pub const MAX_THUMBNAIL_BYTES: usize = edge_protocol::MEDIA_ARTWORK_MAX_BYTES;

#[derive(Debug, thiserror::Error)]
pub enum ArtError {
    #[error("artwork isn't a local file or data URI")]
    NotLocal,
    #[error("artwork path isn't a regular file")]
    NotRegularFile,
    #[error("artwork is larger than {MAX_SOURCE_BYTES} bytes")]
    TooLarge,
    #[error("artwork has more than {MAX_PIXELS} pixels")]
    TooManyPixels,
    #[error("data URI isn't base64")]
    BadDataUri,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Image(#[from] image::ImageError),
    #[error("artwork wouldn't fit in {MAX_THUMBNAIL_BYTES} bytes")]
    ThumbnailTooLarge,
}

/// A JPEG thumbnail and the SHA-256 that names it on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub hash: [u8; 32],
    pub jpeg: Vec<u8>,
}

/// Reads the art URL's bytes. Blocking; run it off the async runtime.
pub fn load(url: &str) -> Result<Vec<u8>, ArtError> {
    match ArtSource::classify(url) {
        ArtSource::File(path) => read_file(&path),
        ArtSource::Data => decode_data_uri(url),
        _ => Err(ArtError::NotLocal),
    }
}

/// Opens without following a final symlink and without blocking on a FIFO,
/// then insists on a regular file within the size limit.
fn read_file(path: &str) -> Result<Vec<u8>, ArtError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|error| {
        // ELOOP: the final component is a symlink.
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return ArtError::NotRegularFile;
        }
        ArtError::Io(error)
    })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(ArtError::NotRegularFile);
    }
    if metadata.len() > MAX_SOURCE_BYTES as u64 {
        return Err(ArtError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    // The file may grow after the check.
    file.take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(ArtError::TooLarge);
    }
    Ok(bytes)
}

/// `data:[<type>][;base64],<data>`. Only base64 payloads are images worth
/// decoding. The length limit applies before decoding.
fn decode_data_uri(url: &str) -> Result<Vec<u8>, ArtError> {
    if url.len() > MAX_SOURCE_BYTES {
        return Err(ArtError::TooLarge);
    }
    let (header, payload) = url.split_once(',').ok_or(ArtError::BadDataUri)?;
    if !header.to_ascii_lowercase().ends_with(";base64") {
        return Err(ArtError::BadDataUri);
    }
    base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .map_err(|_| ArtError::BadDataUri)
}

/// Decodes any supported format (detected from the content: Chromium's art
/// files have no extension) and re-encodes a thumbnail.
pub fn thumbnail(bytes: &[u8]) -> Result<Thumbnail, ArtError> {
    let (width, height) = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ArtError::TooManyPixels);
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(MAX_PIXELS * 4);
    reader.limits(limits);
    let image = reader.decode()?;

    for edge in [THUMBNAIL_EDGE, THUMBNAIL_EDGE / 2] {
        let scaled = fit(&image, edge);
        let rgb = DynamicImage::ImageRgb8(scaled.to_rgb8());
        for quality in [85, 70, 55, 40] {
            let mut jpeg = Vec::new();
            rgb.write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, quality))?;
            if jpeg.len() <= MAX_THUMBNAIL_BYTES {
                return Ok(Thumbnail {
                    hash: Sha256::digest(&jpeg).into(),
                    jpeg,
                });
            }
        }
    }
    Err(ArtError::ThumbnailTooLarge)
}

/// Shrinks to fit `edge`, never enlarging.
fn fit(image: &DynamicImage, edge: u32) -> DynamicImage {
    if image.width() <= edge && image.height() <= edge {
        image.clone()
    } else {
        image.thumbnail(edge, edge)
    }
}

/// Recently made thumbnails. Keys identify a player's track and art URL;
/// failures are remembered too, so a bad file isn't decoded again for the
/// same track.
#[derive(Debug)]
pub struct ArtCache<K> {
    entries: VecDeque<(K, Option<Arc<Thumbnail>>)>,
    max_entries: usize,
    max_bytes: usize,
}

impl<K: PartialEq> ArtCache<K> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_entries,
            max_bytes,
        }
    }

    /// `Some(None)` is a remembered failure. Marks the entry recently used.
    pub fn get(&mut self, key: &K) -> Option<Option<Arc<Thumbnail>>> {
        let index = self.entries.iter().position(|(entry, _)| entry == key)?;
        let entry = self.entries.remove(index)?;
        let value = entry.1.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    pub fn by_hash(&self, hash: &[u8; 32]) -> Option<Arc<Thumbnail>> {
        self.entries
            .iter()
            .filter_map(|(_, thumbnail)| thumbnail.as_ref())
            .find(|thumbnail| &thumbnail.hash == hash)
            .cloned()
    }

    pub fn insert(&mut self, key: K, value: Option<Arc<Thumbnail>>) {
        self.entries.retain(|(entry, _)| *entry != key);
        self.entries.push_back((key, value));
        while self.entries.len() > self.max_entries || self.bytes() > self.max_bytes {
            self.entries.pop_front();
        }
    }

    fn bytes(&self) -> usize {
        self.entries
            .iter()
            .filter_map(|(_, thumbnail)| thumbnail.as_ref())
            .map(|thumbnail| thumbnail.jpeg.len())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x * y) % 256) as u8])
        });
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn thumbnails_fit_the_limits_and_are_named_by_their_hash() {
        let thumbnail = thumbnail(&png(1600, 900)).unwrap();
        assert!(thumbnail.jpeg.len() <= MAX_THUMBNAIL_BYTES);
        let decoded = image::load_from_memory(&thumbnail.jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (512, 288));
        assert_eq!(
            thumbnail.hash,
            <[u8; 32]>::from(Sha256::digest(&thumbnail.jpeg))
        );
    }

    #[test]
    fn small_art_is_not_enlarged() {
        let decoded = image::load_from_memory(&thumbnail(&png(64, 64)).unwrap().jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (64, 64));
    }

    #[test]
    fn format_comes_from_the_content_not_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".org.chromium.Chromium.abc123");
        std::fs::write(&path, png(100, 100)).unwrap();
        let bytes = load(&format!("file://{}", path.display())).unwrap();
        assert!(thumbnail(&bytes).is_ok());
    }

    #[test]
    fn hostile_art_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "not an image").unwrap();
        let bytes = load(&format!("file://{}", text.display())).unwrap();
        assert!(thumbnail(&bytes).is_err(), "a non-image");

        #[cfg(unix)]
        {
            let link = dir.path().join("cover.png");
            std::fs::write(dir.path().join("real.png"), png(10, 10)).unwrap();
            std::os::unix::fs::symlink(dir.path().join("real.png"), &link).unwrap();
            assert!(matches!(
                load(&format!("file://{}", link.display())),
                Err(ArtError::NotRegularFile)
            ));
        }

        let big = dir.path().join("big.png");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_SOURCE_BYTES as u64 + 1).unwrap();
        assert!(matches!(
            load(&format!("file://{}", big.display())),
            Err(ArtError::TooLarge)
        ));

        assert!(matches!(
            load(&format!("file://{}", dir.path().display())),
            Err(ArtError::NotRegularFile) | Err(ArtError::Io(_))
        ));
        assert!(matches!(
            load("https://example.com/a.png"),
            Err(ArtError::NotLocal)
        ));
    }

    #[test]
    fn images_that_decode_too_large_are_refused() {
        // A tiny BMP whose header claims 5000 x 5000 pixels (BMP headers
        // carry no checksum, so the claim is read as written).
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::new(1, 1))
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Bmp)
            .unwrap();
        bytes[18..22].copy_from_slice(&5000i32.to_le_bytes());
        bytes[22..26].copy_from_slice(&5000i32.to_le_bytes());
        let result = thumbnail(&bytes);
        assert!(matches!(result, Err(ArtError::TooManyPixels)), "{result:?}");
    }

    #[test]
    fn data_uris_are_decoded_within_the_limit() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(png(8, 8));
        let bytes = load(&format!("data:image/png;base64,{encoded}")).unwrap();
        assert!(thumbnail(&bytes).is_ok());
        assert!(matches!(
            load("data:image/png,rawbytes"),
            Err(ArtError::BadDataUri)
        ));
        let huge = format!("data:image/png;base64,{}", "A".repeat(MAX_SOURCE_BYTES));
        assert!(matches!(load(&huge), Err(ArtError::TooLarge)));
    }

    #[test]
    fn the_cache_evicts_the_least_recently_used() {
        let thumb = |n: u8| {
            Some(Arc::new(Thumbnail {
                hash: [n; 32],
                jpeg: vec![0; 10],
            }))
        };
        let mut cache = ArtCache::new(2, 1000);
        cache.insert(1, thumb(1));
        cache.insert(2, thumb(2));
        assert!(cache.get(&1).is_some());
        cache.insert(3, thumb(3));
        assert!(cache.get(&2).is_none(), "2 was least recently used");
        assert!(cache.by_hash(&[1; 32]).is_some());

        let mut small = ArtCache::new(10, 15);
        small.insert(1, thumb(1));
        small.insert(2, thumb(2));
        assert!(small.get(&1).is_none(), "over the byte budget");
        small.insert(4, None);
        assert_eq!(small.get(&4), Some(None), "failures are remembered");
    }
}
