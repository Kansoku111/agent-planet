//! Names of app-managed attachments shared by the server and the task runners.

/// Whether a file name has the image attachment form. Keep it a single path component before
/// using it for access to the attachments directory.
pub fn is_image_file(file: &str) -> bool {
    file.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && stem
                .chars()
                .all(|c| matches!(c, 'a'..='f' | '0'..='9' | '-'))
            && matches!(extension, "png" | "jpg" | "gif" | "webp")
    })
}
