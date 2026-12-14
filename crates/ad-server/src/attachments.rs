//! Files attached to messages (the old server/attachments.js). Images go to the model as
//! pictures; any other file is kept under its own name and the model gets its path.
//!
//! Only names the server made are ever read or deleted: `<uuid>.<image extension>` or
//! `<uuid>/<safe name>`.

use std::path::{Path, PathBuf};

pub use ad_core::attachments::is_image_file;
use ad_core::{CancellationToken, ContentBlock, Tool as _, ToolContext};
use ad_tools::ReadTool;
use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tasks::model::FileRef;

pub const MAX_BYTES: usize = 10 * 1024 * 1024;

const IMAGE_TYPES: [(&str, &str); 4] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Upload {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime_type: String,
    /// Base64.
    #[serde(default)]
    pub data: String,
}

fn other_file_name(file: &str) -> Option<(&str, &str)> {
    let (id, name) = file.split_once('/')?;
    let id_ok = id.len() == 36 && id.chars().all(|c| matches!(c, 'a'..='f' | '0'..='9' | '-'));
    let name_ok = !name.is_empty()
        && !name.chars().all(|c| c == '.')
        && !name.chars().any(|c| "/\\:*?\"<>|".contains(c) || c < ' ');
    (id_ok && name_ok).then_some((id, name))
}

/// The attachment's path, or `None` for a name the server never made.
pub fn path_of(dir: &Path, file: &str) -> Option<PathBuf> {
    if is_image_file(file) {
        Some(dir.join(file))
    } else {
        other_file_name(file).map(|(id, name)| dir.join(id).join(name))
    }
}

/// A file name safe to create on Windows, keeping as much of the original as possible.
fn safe_file_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if "/\\:*?\"<>|".contains(c) || c < ' ' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut safe = replaced.trim_end_matches(['.', ' ']).trim().to_string();
    if safe.chars().count() > 120 {
        let extension: String = match safe.rsplit_once('.') {
            Some((_, extension)) => format!(".{extension}").chars().take(20).collect(),
            None => String::new(),
        };
        let stem: String = safe.chars().take(120 - extension.chars().count()).collect();
        safe = format!("{stem}{extension}")
            .trim_end_matches(['.', ' '])
            .to_string();
    }
    if safe.is_empty() || safe.chars().all(|c| c == '.') {
        safe = "file".into();
    }
    let stem = safe.split('.').next().unwrap_or("").to_ascii_lowercase();
    let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    if reserved {
        safe = format!("_{safe}");
    }
    safe
}

/// `attachment.add`: saves the upload and answers with how to refer to it.
pub fn add(dir: &Path, upload: Upload) -> anyhow::Result<Value> {
    // Base64 is 4/3 the size; refuse before decoding what is surely too large.
    if upload.data.len() > MAX_BYTES / 3 * 4 + 8 {
        bail!("ファイルは 10MB 以下にしてください");
    }
    let bytes = STANDARD
        .decode(upload.data.as_bytes())
        .context("ファイルの内容を読めませんでした")?;
    if bytes.is_empty() {
        bail!("ファイルが空です");
    }
    if bytes.len() > MAX_BYTES {
        bail!("ファイルは 10MB 以下にしてください");
    }
    let id = uuid::Uuid::new_v4().to_string();
    let name: String = upload.name.chars().take(200).collect();
    let file = match IMAGE_TYPES
        .iter()
        .find(|(mime, _)| *mime == upload.mime_type)
    {
        Some((_, extension)) => format!("{id}.{extension}"),
        None => format!("{id}/{}", safe_file_name(&name)),
    };
    let path = path_of(dir, &file).context("不正なファイル名です")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, bytes).context("ファイルを保存できませんでした")?;
    let name = if name.is_empty() { file.clone() } else { name };
    Ok(json!({ "file": file, "mimeType": upload.mime_type, "name": name }))
}

/// Saves a picture a tool returned, for the task view to show; its name, or None for a type an
/// attachment cannot have (the model still got it). The data is base64 as `ContentBlock::Image`.
pub fn save_tool_picture(
    dir: &Path,
    media_type: &str,
    data: &str,
) -> anyhow::Result<Option<String>> {
    let Some((_, extension)) = IMAGE_TYPES.iter().find(|(mime, _)| *mime == media_type) else {
        return Ok(None);
    };
    if data.len() > MAX_BYTES / 3 * 4 + 8 {
        return Ok(None);
    }
    let bytes = STANDARD.decode(data.as_bytes())?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let file = format!("{}.{extension}", uuid::Uuid::new_v4());
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(&file), bytes)?;
    Ok(Some(file))
}

/// An attached picture, still to be loaded.
pub struct Picture {
    pub path: PathBuf,
    /// The name the user gave it, for error messages.
    pub name: String,
}

/// The message the model gets: the text, with the paths of attached files that are not
/// images. The images follow it, each loaded with [`picture`].
pub fn message_content(
    dir: &Path,
    text: &str,
    attached: &[FileRef],
) -> anyhow::Result<(Vec<ContentBlock>, Vec<Picture>)> {
    let mut files = Vec::new();
    let mut pictures = Vec::new();
    for entry in attached {
        let path = path_of(dir, &entry.file)
            .with_context(|| format!("不正な添付ファイルです: {}", entry.file))?;
        if !path.is_file() {
            bail!("添付ファイルが見つかりません: {}", entry.name);
        }
        if is_image_file(&entry.file) {
            pictures.push(Picture {
                path,
                name: entry.name.clone(),
            });
        } else {
            files.push(format!("- {}", path.display()));
        }
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(text.to_string());
    }
    if !files.is_empty() {
        parts.push(format!("[添付ファイル]\n{}", files.join("\n")));
    }
    let mut content = Vec::new();
    if !parts.is_empty() {
        content.push(ContentBlock::text(parts.join("\n\n")));
    }
    Ok((content, pictures))
}

/// The picture as the model gets it. It goes through the same preparation as an image the
/// `read` tool opens (as the old app did), so that no provider refuses it for its size: it
/// stays in the history and is sent again with every later request.
pub async fn picture(picture: &Picture, context: &ToolContext) -> anyhow::Result<ContentBlock> {
    let arguments = json!({ "file_path": picture.path.to_string_lossy() });
    let output = ReadTool
        .execute(
            "attachment",
            arguments,
            context,
            CancellationToken::new(),
            None,
        )
        .await;
    let mut reason = String::new();
    for block in output.content {
        match block {
            ContentBlock::Image { .. } if !output.is_error => return Ok(block),
            ContentBlock::Text { text } => reason = text,
            _ => {}
        }
    }
    // The text of a failure; a file that is no picture is read as text.
    let reason = if output.is_error {
        reason
    } else {
        "画像ではありません".to_string()
    };
    Err(anyhow!(
        "添付の画像を読めません: {}（{reason}）",
        picture.name
    ))
}

/// Deletes attachments. A file that is not an image is alone in its folder, which goes too.
pub fn remove(dir: &Path, files: &[String]) {
    for file in files {
        let Some(path) = path_of(dir, file) else {
            continue;
        };
        let result = if is_image_file(file) {
            std::fs::remove_file(&path)
        } else {
            match path.parent() {
                Some(folder) => std::fs::remove_dir_all(folder),
                None => continue,
            }
        };
        if let Err(error) = result
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cannot delete the attachment {file}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_server_made_names_resolve() {
        let dir = Path::new("a");
        assert!(path_of(dir, "0a-1.png").is_some());
        let uuid = "0".repeat(36);
        assert!(path_of(dir, &format!("{uuid}/report.txt")).is_some());
        for bad in ["../x.png", "x.exe", "a/b.txt", &format!("{uuid}/..")] {
            assert!(path_of(dir, bad).is_none(), "{bad}");
        }
        assert_eq!(safe_file_name("a:b?.txt. "), "a_b_.txt");
        assert_eq!(safe_file_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_file_name(".."), "file");
    }
}
