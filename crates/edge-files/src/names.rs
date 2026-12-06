//! File names that are safe and portable on every receiver.

use unicode_normalization::UnicodeNormalization;

use edge_protocol::FILE_NAME_MAX_BYTES;

/// Windows device names, refused with or without an extension.
const DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A name safe to create on Linux, Windows and Android: no separators,
/// control or Windows-invalid characters, no leading `.` or `-`, no trailing
/// dots or spaces, no device names, NFC, at most 255 bytes. Never empty.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .nfc()
        .filter(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
        })
        .collect();
    let mut cleaned = cleaned
        .trim_end_matches(['.', ' '])
        .trim_start()
        .to_string();
    // Hidden files and option-like names are renamed, not dropped.
    if cleaned.starts_with('.') || cleaned.starts_with('-') {
        cleaned.replace_range(0..1, "_");
    }
    let stem = cleaned.split('.').next().unwrap_or("").trim_end();
    if DEVICE_NAMES
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        cleaned.insert(0, '_');
    }
    if cleaned.is_empty() {
        cleaned = "file".into();
    }
    fit(&cleaned, "")
}

/// The `n`th alternative for a taken name: `name (n).ext`, still within the
/// byte limit (the stem is shortened, the extension kept).
pub fn numbered(name: &str, n: u32) -> String {
    if n == 0 {
        return fit(name, "");
    }
    fit(name, &format!(" ({n})"))
}

/// Shortens the stem at a character boundary so that stem + suffix +
/// extension fits [`FILE_NAME_MAX_BYTES`].
fn fit(name: &str, suffix: &str) -> String {
    let (stem, extension) = split_extension(name);
    let budget = FILE_NAME_MAX_BYTES.saturating_sub(suffix.len() + extension.len());
    let mut cut = stem.len().min(budget);
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem = if cut == 0 { "file" } else { &stem[..cut] };
    let mut result = format!("{stem}{suffix}{extension}");
    // An absurdly long extension: keep the whole name within the limit.
    if result.len() > FILE_NAME_MAX_BYTES {
        let mut cut = FILE_NAME_MAX_BYTES;
        while !result.is_char_boundary(cut) {
            cut -= 1;
        }
        result.truncate(cut);
    }
    result
}

/// `("photo", ".jpg")`; a leading dot isn't an extension.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 16 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_names_become_safe() {
        for (raw, safe) in [
            ("../../etc/passwd", "_...etcpasswd"),
            ("a/b\\c", "abc"),
            ("C:\\Windows", "CWindows"),
            ("report.txt:secret", "report.txtsecret"),
            ("name\0with\nnul", "namewithnul"),
            (".bashrc", "_bashrc"),
            ("-rf", "_rf"),
            ("trailing. . ", "trailing"),
            ("CON", "_CON"),
            ("con.txt", "_con.txt"),
            ("COM1.log", "_COM1.log"),
            ("CONSOLE.txt", "CONSOLE.txt"),
            ("", "file"),
            ("...", "file"),
            ("<>|?*", "file"),
        ] {
            assert_eq!(sanitize(raw), safe, "{raw:?}");
        }
    }

    #[test]
    fn names_are_nfc() {
        // "é" as e + combining acute becomes one code point.
        assert_eq!(sanitize("cafe\u{301}.png"), "caf\u{e9}.png");
    }

    #[test]
    fn long_names_keep_their_extension_after_numbering() {
        let long = format!("{}.jpeg", "é".repeat(200));
        let safe = sanitize(&long);
        assert!(safe.len() <= FILE_NAME_MAX_BYTES && safe.ends_with(".jpeg"));
        let tenth = numbered(&safe, 10);
        assert!(tenth.len() <= FILE_NAME_MAX_BYTES, "{}", tenth.len());
        assert!(tenth.ends_with(" (10).jpeg"));
        assert_eq!(numbered("photo.jpg", 2), "photo (2).jpg");
        assert_eq!(numbered("archive", 1), "archive (1)");
    }
}
