use image::ImageFormat;
use std::{collections::BTreeMap, path::Path};

const FORMATS: &[(&str, &str, Option<ImageFormat>)] = &[
    ("jpg", "image/jpeg", Some(ImageFormat::Jpeg)),
    ("jpeg", "image/jpeg", Some(ImageFormat::Jpeg)),
    ("png", "image/png", Some(ImageFormat::Png)),
    ("webp", "image/webp", Some(ImageFormat::WebP)),
    ("bmp", "image/bmp", Some(ImageFormat::Bmp)),
    ("gif", "image/gif", None),
    ("avif", "image/avif", None),
    ("mp4", "video/mp4", None),
    ("m4v", "video/mp4", None),
    ("webm", "video/webm", None),
    ("mp3", "audio/mpeg", None),
    ("wav", "audio/wav", None),
    ("ogg", "audio/ogg", None),
    ("flac", "audio/flac", None),
    ("pdf", "application/pdf", None),
    ("txt", "text/plain; charset=utf-8", None),
    ("md", "text/plain; charset=utf-8", None),
    ("json", "text/plain; charset=utf-8", None),
    ("log", "text/plain; charset=utf-8", None),
    ("csv", "text/plain; charset=utf-8", None),
    ("toml", "text/plain; charset=utf-8", None),
    ("yaml", "text/plain; charset=utf-8", None),
    ("yml", "text/plain; charset=utf-8", None),
    ("rs", "text/plain; charset=utf-8", None),
    ("go", "text/plain; charset=utf-8", None),
    ("py", "text/plain; charset=utf-8", None),
    ("js", "text/plain; charset=utf-8", None),
    ("ts", "text/plain; charset=utf-8", None),
    ("css", "text/plain; charset=utf-8", None),
    ("html", "text/plain; charset=utf-8", None),
    ("xml", "text/plain; charset=utf-8", None),
    ("sh", "text/plain; charset=utf-8", None),
    ("ini", "text/plain; charset=utf-8", None),
];
fn lookup(path: &str) -> Option<&'static (&'static str, &'static str, Option<ImageFormat>)> {
    let ext = Path::new(path).extension()?.to_str()?;
    FORMATS.iter().find(|(e, _, _)| e.eq_ignore_ascii_case(ext))
}
pub fn preview_mime(path: &str) -> Option<&'static str> {
    lookup(path).map(|(_, mime, _)| *mime)
}
pub fn thumbnail_format(path: &str) -> Option<ImageFormat> {
    lookup(path).and_then(|(_, _, fmt)| *fmt)
}
pub fn preview_mimes() -> BTreeMap<&'static str, &'static str> {
    FORMATS.iter().map(|(ext, mime, _)| (*ext, *mime)).collect()
}
pub fn thumbnail_exts() -> Vec<&'static str> {
    FORMATS
        .iter()
        .filter_map(|(ext, _, fmt)| fmt.is_some().then_some(*ext))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn advertised_formats_match_routes() {
        for (ext, mime, fmt) in FORMATS {
            let path = format!("folder/fixture.{}", ext.to_ascii_uppercase());
            assert_eq!(preview_mime(&path), Some(*mime));
            assert_eq!(thumbnail_format(&path), *fmt);
            assert_eq!(preview_mimes()[ext], *mime);
            assert_eq!(thumbnail_exts().contains(ext), fmt.is_some());
        }
        assert!(preview_mime("folder.jpg/no-extension").is_none());
        assert!(preview_mime(".png").is_none());
        assert!(thumbnail_format("file.svg").is_none());
    }
}
