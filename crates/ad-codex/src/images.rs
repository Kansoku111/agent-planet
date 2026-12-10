//! Image generation: a GPT model on the user's ChatGPT subscription draws with Codex's
//! built-in image tool, on the account server. The old app's imagegen.js and the image part of
//! codex-app-server.js.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::account::AccountService;
use crate::home;
use crate::limits::SIGN_IN_HINT;
use crate::server::{AppServer, ServerEvent};

/// The old app's value.
pub const TURN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Economical for making one tool call; without it, the account's default model.
const PREFERRED_MODEL: &str = "gpt-6-luna";
const DISABLED: &str = "画像生成は設定で無効になっています。";
const CANCELLED: &str = "画像の生成を中止しました。";

pub const TOOL_NAME: &str = "generate_image";
pub const TOOL_DESCRIPTION: &str = "Generate an image with OpenAI's image model (GPT on the user's ChatGPT subscription) and save it in the workspace. \
Use it whenever the user asks for an illustration, picture, icon, photo-like image or other raster artwork, \
including when they ask for GPT to draw it: call it yourself. \
Write a detailed prompt in English (subject, style, composition, colors, any text to draw). \
Pass reference_images to edit an existing image or keep a subject consistent. One call makes one image and takes 20-90 seconds. \
The result gives the saved path; open it with an image-reading tool if you need to check it.";

const OUTPUT_DIR: &str = "generated-images";
const SIZES: [&str; 4] = ["auto", "1024x1024", "1536x1024", "1024x1536"];
const QUALITIES: [&str; 4] = ["auto", "low", "medium", "high"];
const BACKGROUNDS: [&str; 3] = ["auto", "opaque", "transparent"];
const FORMATS: [&str; 3] = ["png", "jpeg", "webp"];
const MAX_REFERENCES: usize = 4;
const MAX_REFERENCE_BYTES: u64 = 20 * 1024 * 1024;

/// The JSON Schema of `generate_image`'s arguments.
pub static TOOL_PARAMETERS: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string", "description": "What to draw, in detail." },
            "filename": { "type": "string", "description": format!("File name (without folder) for the image, e.g. \"cat-watercolor\". Saved under {OUTPUT_DIR}/ in the workspace; an existing file is never overwritten.") },
            "size": { "type": "string", "enum": SIZES, "description": "Image size. auto (default) lets the model choose." },
            "quality": { "type": "string", "enum": QUALITIES, "description": "Rendering quality. Higher is slower and uses more of the ChatGPT allowance." },
            "background": { "type": "string", "enum": BACKGROUNDS, "description": "transparent needs png or webp." },
            "format": { "type": "string", "enum": FORMATS, "description": "File format (default png)." },
            "reference_images": { "type": "array", "items": { "type": "string" }, "maxItems": MAX_REFERENCES, "description": "Paths (relative to the workspace or absolute) of images to edit or use as references." },
        },
        "required": ["prompt"],
    })
});

/// Whether the user keeps image generation on, asked again when a queued request starts.
pub type Enabled = Arc<dyn Fn() -> bool + Send + Sync>;

/// What to draw.
struct Request {
    prompt: String,
    references: Vec<PathBuf>,
    size: &'static str,
    quality: &'static str,
    background: &'static str,
    format: &'static str,
}

struct Drawn {
    bytes: Vec<u8>,
    /// `png`, `jpeg` or `webp`, from the bytes.
    format: &'static str,
    revised_prompt: Option<String>,
    token_usage: Value,
    elapsed: Duration,
}

/// Where a call of the tool works.
pub struct Folders<'a> {
    pub workspace: &'a Path,
    /// The app's attachments: a copy goes there for the task view to show.
    pub previews: &'a Path,
}

pub struct Images {
    account: Arc<AccountService>,
    /// One image at a time, in the order asked.
    queue: tokio::sync::Mutex<()>,
    turn_timeout: Duration,
}

fn pick(value: &Value, allowed: &'static [&'static str], fallback: &'static str) -> &'static str {
    value
        .as_str()
        .and_then(|value| allowed.iter().find(|known| **known == value))
        .copied()
        .unwrap_or(fallback)
}

/// A name safe for a file, from the wanted name or else the prompt.
fn file_stem(name: &str, prompt: &str, now: chrono::DateTime<chrono::Local>) -> String {
    let source = if name.is_empty() { prompt } else { name };
    let base = source
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let without_extension = match base.rsplit_once('.') {
        Some((stem, extension))
            if (2..=5).contains(&extension.len())
                && extension.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            stem
        }
        _ => base,
    };
    let mut stem = String::new();
    for c in without_extension.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            stem.push(c);
        } else if !stem.ends_with('-') {
            stem.push('-');
        }
    }
    let stem: String = stem.trim_matches('-').chars().take(48).collect();
    let stem = stem.trim_end_matches('-');
    if stem.is_empty() {
        format!("image-{}", now.format("%Y%m%d-%H%M%S"))
    } else {
        stem.to_string()
    }
}

/// Whether `file` names a place on another computer or a device (`\\host\share`,
/// `//host/share`, `\\?\UNC\…`, `\\.\…`). The app looks at it outside the sandbox, and
/// reaching a network path would send the user's Windows sign-in (NTLM) to that host. A
/// local path, absolute or not, is fine.
fn names_another_place(file: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let mut start = file.chars();
    let separator = |c: Option<char>| matches!(c, Some('\\' | '/'));
    if !(separator(start.next()) && separator(start.next())) {
        return false;
    }
    // `\\?\C:\…` is a local drive written the long way.
    let rest = &file[2..];
    let drive = rest
        .strip_prefix("?\\")
        .or_else(|| rest.strip_prefix("?/"))
        .map(str::as_bytes);
    !matches!(drive, Some([letter, b':', ..]) if letter.is_ascii_alphabetic())
}

fn reference_path(file: &str, workspace: &Path) -> anyhow::Result<PathBuf> {
    if names_another_place(file) {
        bail!("{file}: network paths and devices cannot be used as references");
    }
    let path = workspace.join(file);
    let image = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["png", "jpg", "jpeg", "webp", "gif"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
    if !image {
        bail!("{file}: only PNG, JPEG, WebP and GIF images can be used as references");
    }
    let metadata = std::fs::metadata(&path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .with_context(|| format!("{file}: file not found"))?;
    if metadata.len() > MAX_REFERENCE_BYTES {
        bail!("{file}: larger than 20 MB");
    }
    Ok(std::path::absolute(&path)?)
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse(arguments: &Value, workspace: &Path) -> anyhow::Result<Request> {
    let prompt = text_of(&arguments["prompt"]).trim().to_string();
    if prompt.is_empty() {
        bail!("prompt is required");
    }
    let format = pick(&arguments["format"], &FORMATS, "png");
    let background = pick(&arguments["background"], &BACKGROUNDS, "auto");
    if background == "transparent" && format == "jpeg" {
        bail!("a transparent background needs png or webp");
    }
    let references = arguments["reference_images"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_REFERENCES)
        .map(|file| reference_path(&text_of(file), workspace))
        .collect::<anyhow::Result<_>>()?;
    Ok(Request {
        prompt,
        references,
        size: pick(&arguments["size"], &SIZES, "auto"),
        quality: pick(&arguments["quality"], &QUALITIES, "auto"),
        background,
        format,
    })
}

/// Creates `dir/stem.ext`, or `stem-2.ext` and so on: never over an existing file, also when
/// several calls save at once.
fn save_new(dir: &Path, stem: &str, extension: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    for index in 1.. {
        let suffix = if index == 1 {
            String::new()
        } else {
            format!("-{index}")
        };
        let file = dir.join(format!("{stem}{suffix}.{extension}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
        {
            Ok(mut out) => {
                out.write_all(bytes)
                    .with_context(|| format!("cannot write {}", file.display()))?;
                return Ok(file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("cannot write {}", file.display()));
            }
        }
    }
    unreachable!("the loop returns")
}

/// Saves the image in the workspace and a preview in the attachments; the tool's result.
fn store(
    drawn: &Drawn,
    arguments: &Value,
    request: &Request,
    folders: &Folders<'_>,
) -> anyhow::Result<String> {
    let extension = if drawn.format == "jpeg" {
        "jpg"
    } else {
        drawn.format
    };
    let stem = file_stem(
        &text_of(&arguments["filename"]),
        &request.prompt,
        chrono::Local::now(),
    );
    let file = save_new(
        &folders.workspace.join(OUTPUT_DIR),
        &stem,
        extension,
        &drawn.bytes,
    )?;
    let shown = file
        .strip_prefix(folders.workspace)
        .unwrap_or(&file)
        .to_string_lossy()
        .replace('\\', "/");
    let mut lines = vec![format!(
        "Saved the image to {shown} (unknown size, {}, {} KB, {}s).",
        drawn.format,
        (drawn.bytes.len() + 512) / 1024,
        (drawn.elapsed.as_millis() + 500) / 1000,
    )];
    if request.format != drawn.format {
        lines.push(format!(
            "Requested {}; Codex returned {format}, so the original {format} was kept without conversion.",
            request.format,
            format = drawn.format
        ));
    }
    if let Some(revised) = &drawn.revised_prompt {
        lines.push(format!("Prompt the image model used: {revised}"));
    }
    if drawn.token_usage["total"].is_object() {
        lines.push(format!(
            "Codex token usage: {} input, {} output.",
            drawn.token_usage["total"]["inputTokens"], drawn.token_usage["total"]["outputTokens"]
        ));
    }
    // A name the attachments accept.
    let preview = uuid::Uuid::new_v4().to_string();
    save_new(folders.previews, &preview, extension, &drawn.bytes)?;
    lines.push(format!("[agent-desk-preview] {preview}.{extension}"));
    Ok(lines.join("\n"))
}

fn is_thread_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn format_of(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("png")
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        Some("jpeg")
    } else if bytes.get(8..12) == Some(b"WEBP") {
        Some("webp")
    } else {
        None
    }
}

/// The inline result, if it is base64 (rather than a message).
fn inline_image(result: &str) -> Option<Vec<u8>> {
    if result.len() <= 64 {
        return None;
    }
    let data = match result.strip_prefix("data:image/") {
        Some(rest) => rest.split_once(";base64,")?.1,
        None => result,
    };
    let compact: String = data.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    STANDARD.decode(compact).ok()
}

/// A file Codex says it saved, which must be among this thread's images.
fn read_generated(root: &Path, file: &Path) -> anyhow::Result<Vec<u8>> {
    let real = std::fs::canonicalize(file).context("Codex image file is missing")?;
    let root = std::fs::canonicalize(root).context("Codex image folder is missing")?;
    if !real.starts_with(&root) || real == root {
        bail!("Codex image path is outside this thread generated-images directory");
    }
    Ok(std::fs::read(real)?)
}

/// The image of a finished turn: the last completed one's file or inline data, else the newest
/// file in the thread's folder.
fn image_of(codex_home: &Path, thread: &str, items: &[Value]) -> anyhow::Result<Drawn> {
    let last = items.iter().rfind(|item| {
        item["type"] == "imageGeneration"
            && item["failure"].is_null()
            && item["status"] == "completed"
    });
    let root = codex_home.join("generated_images").join(thread);
    let mut bytes = None;
    if let Some(item) = last {
        if let Some(saved) = item["savedPath"].as_str().filter(|path| !path.is_empty()) {
            bytes = Some(read_generated(&root, Path::new(saved))?);
        } else {
            bytes = item["result"].as_str().and_then(inline_image);
        }
    }
    if bytes.is_none() {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        ["png", "jpg", "jpeg", "webp"]
                            .iter()
                            .any(|known| extension.eq_ignore_ascii_case(known))
                    })
            })
            .collect();
        files.sort();
        if let Some(file) = files.last() {
            bytes = Some(read_generated(&root, file)?);
        }
    }
    let bytes = bytes
        .filter(|bytes| !bytes.is_empty())
        .context("Codex completed without an image result")?;
    let format = format_of(&bytes).context("Codex returned an unrecognized image format")?;
    Ok(Drawn {
        bytes,
        format,
        revised_prompt: last
            .and_then(|item| item["revisedPrompt"].as_str())
            .map(str::to_string),
        token_usage: Value::Null,
        elapsed: Duration::ZERO,
    })
}

/// Collects a turn's items until it ends.
async fn follow_turn(
    events: &mut mpsc::UnboundedReceiver<ServerEvent>,
    thread: &str,
    items: &mut Vec<Value>,
    token_usage: &mut Value,
) -> anyhow::Result<()> {
    loop {
        let (method, params) = match events.recv().await {
            Some(ServerEvent::Notification { method, params }) => (method, params),
            Some(ServerEvent::Stopped) | None => {
                bail!("Codex app-server stopped during image generation")
            }
        };
        if params["threadId"] != thread {
            continue;
        }
        match method.as_str() {
            "item/completed" => items.push(params["item"].clone()),
            "thread/tokenUsage/updated" => *token_usage = params["tokenUsage"].clone(),
            "turn/completed" => {
                let turn = &params["turn"];
                items.extend(turn["items"].as_array().into_iter().flatten().cloned());
                if turn["status"] == "completed" {
                    return Ok(());
                }
                bail!(
                    "Codex image turn {}: {}",
                    turn["status"].as_str().unwrap_or("failed"),
                    turn["error"]["message"]
                        .as_str()
                        .unwrap_or("no image completed")
                );
            }
            _ => {}
        }
    }
}

/// Deletes only this thread's generated output, never the sign-in or configuration.
fn cleanup_thread(codex_home: &Path, thread: &str) -> anyhow::Result<()> {
    if !is_thread_id(thread) {
        bail!("Invalid image cleanup thread ID");
    }
    let parent = codex_home.join("generated_images");
    home::remove_owned_folder(&parent, &parent.join(thread))
}

impl Images {
    pub fn new(account: Arc<AccountService>, turn_timeout: Duration) -> Self {
        Images {
            account,
            queue: tokio::sync::Mutex::new(()),
            turn_timeout,
        }
    }

    /// One call of `generate_image`: draws, saves into the workspace and answers with the
    /// text of the tool's result. Cancelling interrupts the Codex turn, which would otherwise
    /// go on using the allowance: wait for the answer instead of dropping the future.
    pub async fn generate(
        &self,
        arguments: &Value,
        folders: Folders<'_>,
        enabled: &Enabled,
        cancel: &CancellationToken,
    ) -> anyhow::Result<String> {
        if !enabled() {
            bail!(DISABLED);
        }
        let request = parse(arguments, folders.workspace)?;
        let _turn = tokio::select! {
            turn = self.queue.lock() => turn,
            _ = cancel.cancelled() => bail!(CANCELLED),
        };
        // The user may have switched the tool off while this waited behind another image.
        if !enabled() {
            bail!(DISABLED);
        }
        let server = self.account.server.clone();
        let drawn = {
            let _lease = server.lease().await?;
            self.draw(&server, &request, cancel).await?
        };
        store(&drawn, arguments, &request, &folders)
    }

    async fn draw(
        &self,
        server: &Arc<AppServer>,
        request: &Request,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Drawn> {
        if !self.account.read().await?.signed_in {
            bail!(SIGN_IN_HINT);
        }
        let started = Instant::now();
        let list = server
            .request("model/list", json!({ "includeHidden": false }))
            .await?;
        let models = list["data"].as_array().cloned().unwrap_or_default();
        let model = models
            .iter()
            .find(|model| model["model"] == PREFERRED_MODEL)
            .or_else(|| models.iter().find(|model| model["isDefault"] == true))
            .or_else(|| models.first())
            .and_then(|model| model["model"].as_str())
            .context("Codex has no available image model")?
            .to_string();
        let reply = server
            .request(
                "thread/start",
                json!({
                    "model": model, "cwd": home::empty_cwd(server.home()).to_string_lossy(),
                    "approvalPolicy": "never", "sandbox": "read-only", "ephemeral": true,
                    "serviceName": "agent_desk_images",
                }),
            )
            .await?;
        let thread = reply["thread"]["id"]
            .as_str()
            .filter(|id| is_thread_id(id))
            .context("Unexpected Codex image thread ID")?
            .to_string();
        let outcome = self.draw_in(server, &thread, request, cancel).await;
        if let Err(error) = server
            .request("thread/unsubscribe", json!({ "threadId": thread }))
            .await
        {
            tracing::debug!("cannot leave the image conversation: {error}");
        }
        // The bytes are in memory now: keeping a second copy in Codex's folder is no use.
        if let Err(error) = cleanup_thread(server.home(), &thread) {
            tracing::warn!("Codex image cleanup failed: {error}");
        }
        outcome.map(|mut drawn| {
            drawn.elapsed = started.elapsed();
            drawn
        })
    }

    async fn draw_in(
        &self,
        server: &Arc<AppServer>,
        thread: &str,
        request: &Request,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Drawn> {
        if cancel.is_cancelled() {
            bail!(CANCELLED);
        }
        let mut events = server.subscribe();
        let text = format!(
            "Create one image with the image generation tool.\n\
             Prompt: {}\n\
             Requested size: {}; quality: {}; background: {}; format: {}.\n\
             For references, edit/follow the attached local images. Call the tool exactly once, then reply only done.",
            request.prompt, request.size, request.quality, request.background, request.format
        );
        let mut input = vec![json!({ "type": "text", "text": text, "text_elements": [] })];
        input.extend(
            request
                .references
                .iter()
                .map(|path| json!({ "type": "localImage", "path": path.to_string_lossy() })),
        );
        let mut turn_id = None;
        let started = CancellationToken::new();
        let mut items = Vec::new();
        let mut token_usage = Value::Null;
        let turn = async {
            let reply = server
                .request(
                    "turn/start",
                    json!({ "threadId": thread, "effort": "low", "input": input }),
                )
                .await?;
            turn_id = reply["turn"]["id"].as_str().map(str::to_string);
            started.cancel();
            follow_turn(&mut events, thread, &mut items, &mut token_usage).await
        };
        // The turn's ID is needed to interrupt it, so a cancel waits for `turn/start`'s answer
        // (the request has its own time limit).
        let outcome = {
            let turn = tokio::time::timeout(self.turn_timeout, turn);
            tokio::pin!(turn);
            tokio::select! {
                outcome = &mut turn => outcome.unwrap_or_else(|_| {
                    Err(anyhow!("Codex image generation timed out"))
                }),
                _ = async {
                    cancel.cancelled().await;
                    started.cancelled().await;
                } => Err(anyhow!(CANCELLED)),
            }
        };
        if let Err(error) = outcome {
            if let Some(turn) = turn_id
                && let Err(failed) = server
                    .request(
                        "turn/interrupt",
                        json!({ "threadId": thread, "turnId": turn }),
                    )
                    .await
            {
                tracing::debug!("cannot interrupt the image turn: {failed}");
            }
            return Err(error);
        }
        let mut drawn = image_of(server.home(), thread, &items)?;
        drawn.token_usage = token_usage;
        Ok(drawn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn references_on_the_network_are_refused_before_anything_is_reached() {
        let workspace = Path::new("C:\\work");
        for file in [
            "\\\\host\\share\\x.png",
            "//host/share/x.png",
            "\\/host/share/x.png",
            "\\\\?\\UNC\\host\\share\\x.png",
            "\\\\.\\pipe\\x.png",
        ] {
            let error = reference_path(file, workspace).unwrap_err().to_string();
            assert!(error.contains("network paths"), "{file}: {error}");
        }
        for file in [
            "missing.png",
            "C:\\nowhere\\x.png",
            "\\\\?\\C:\\nowhere\\x.png",
        ] {
            let error = reference_path(file, workspace).unwrap_err().to_string();
            assert!(error.contains("file not found"), "{file}: {error}");
        }
    }

    #[test]
    fn file_names_come_from_the_name_or_the_prompt() {
        let at = chrono::TimeZone::with_ymd_and_hms(&chrono::Local, 2026, 1, 2, 3, 4, 5).unwrap();
        assert_eq!(file_stem("Cat Water.PNG", "x", at), "cat-water");
        assert_eq!(file_stem("..\\..\\etc/passwd", "x", at), "passwd");
        assert_eq!(
            file_stem("", "A red fox, jumping!", at),
            "a-red-fox-jumping"
        );
        assert_eq!(file_stem("", "猫の絵", at), "image-20260102-030405");
        let long = file_stem("", &"ab ".repeat(40), at);
        assert!(long.len() <= 48 && !long.ends_with('-'), "{long}");
    }

    #[test]
    fn arguments_are_checked() {
        let dir = std::env::temp_dir();
        let error = |arguments: Value| parse(&arguments, &dir).err().unwrap().to_string();
        assert_eq!(error(json!({})), "prompt is required");
        assert_eq!(
            error(json!({ "prompt": "p", "format": "jpeg", "background": "transparent" })),
            "a transparent background needs png or webp"
        );
        assert!(
            error(json!({ "prompt": "p", "reference_images": ["a.txt"] })).contains("only PNG")
        );
        assert!(
            error(json!({ "prompt": "p", "reference_images": ["missing-7f3a.png"] }))
                .ends_with("file not found")
        );
        let request = parse(
            &json!({ "prompt": " p ", "size": "9x9", "format": "gif" }),
            &dir,
        )
        .unwrap();
        assert_eq!(
            (request.prompt.as_str(), request.size, request.format),
            ("p", "auto", "png")
        );
    }

    #[test]
    fn images_are_found_only_in_the_threads_folder() {
        let home =
            std::env::temp_dir().join(format!("ad-codex-image-{}", uuid::Uuid::new_v4().simple()));
        let root = home.join("generated_images").join("th");
        std::fs::create_dir_all(&root).unwrap();
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        std::fs::write(home.join("secret.png"), png).unwrap();
        let outside = json!({ "type": "imageGeneration", "status": "completed", "savedPath": home.join("secret.png") });
        assert!(
            image_of(&home, "th", &[outside])
                .err()
                .unwrap()
                .to_string()
                .contains("outside")
        );
        assert!(image_of(&home, "th", &[]).is_err());
        let inline = json!({ "type": "imageGeneration", "status": "completed", "revisedPrompt": "r",
            "result": STANDARD.encode([&png[..], &[0u8; 80]].concat()) });
        let drawn = image_of(&home, "th", &[inline]).unwrap();
        assert_eq!(
            (drawn.format, drawn.revised_prompt.as_deref()),
            ("png", Some("r"))
        );
        std::fs::write(root.join("b.jpg"), [0xff, 0xd8, 0xff]).unwrap();
        std::fs::write(root.join("a.png"), png).unwrap();
        let failed = json!({ "type": "imageGeneration", "status": "completed", "failure": { "kind": "x" }, "result": "no" });
        assert_eq!(image_of(&home, "th", &[failed]).unwrap().format, "jpeg");
        cleanup_thread(&home, "th").unwrap();
        assert!(!root.exists() && home.join("secret.png").exists());
        assert!(cleanup_thread(&home, "..").is_err());
        std::fs::remove_dir_all(home).unwrap();
    }
}
