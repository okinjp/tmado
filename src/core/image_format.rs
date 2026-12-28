use image::ImageFormat;
use std::path::Path;

/// Return the image format for `path` when the current `image` dependency was
/// built with a decoder for it.
pub fn image_format_for_path(path: &Path) -> Option<ImageFormat> {
    path.extension()
        .and_then(ImageFormat::from_extension)
        .filter(ImageFormat::reading_enabled)
}

/// Whether tmado's built-in image preview supports `path`.
///
/// This uses the same extension mapping and decoder availability as the
/// `image` crate so UI classification and decoding cannot drift apart.
pub fn is_image_preview(path: &Path) -> bool {
    image_format_for_path(path).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_enabled_reading_formats_are_classified_as_images() {
        let mut checked = 0;
        for format in ImageFormat::all() {
            if !format.reading_enabled() {
                continue;
            }
            for ext in format.extensions_str() {
                let path = format!("sample.{ext}");
                assert!(
                    is_image_preview(Path::new(&path)),
                    "expected {ext} ({format:?}) to be an image"
                );
                checked += 1;
            }
        }
        assert!(checked >= 19);
    }

    #[test]
    fn test_image_preview_recognizes_aliases_and_rejects_other_files() {
        for name in [
            "photo.PNG",
            "photo.jpg",
            "photo.jpeg",
            "photo.jfif",
            "photo.apng",
            "photo.webp",
            "photo.gif",
            "photo.bmp",
            "photo.ico",
            "photo.tif",
            "photo.tiff",
            "photo.tga",
            "photo.qoi",
            "photo.pbm",
            "photo.pgm",
            "photo.ppm",
            "photo.pam",
            "photo.pnm",
            "photo.hdr",
            "photo.exr",
            "photo.ff",
        ] {
            assert!(is_image_preview(Path::new(name)), "{name}");
        }
        for name in [
            "photo.avif",
            "photo.svg",
            "photo.heic",
            "photo.heif",
            "photo.txt",
            "photo.png.txt",
            "png",
        ] {
            assert!(!is_image_preview(Path::new(name)), "{name}");
        }
        assert_eq!(image_format_for_path(Path::new("photo.avif")), None);
        assert_eq!(
            image_format_for_path(Path::new("photo.TIF")),
            Some(ImageFormat::Tiff)
        );
    }
}
