//! Turns a `tools/call` result into model content, following the old app.
//!
//! It works on raw JSON: the result comes from an untrusted server, and a block
//! type this client does not know must become a note instead of a failed call.

use ad_core::{ContentBlock, ToolOutput};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

/// Limits the old app's attachment store applied to tool images.
const MAX_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_IMAGES: usize = 20;

pub(crate) fn tool_output(server: &str, tool: &str, result: &Value) -> ToolOutput {
    let empty = Vec::new();
    let blocks = result
        .get("content")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
    let mut details = json!({ "mcp": { "server": server, "tool": tool } });
    if let Some(structured) = result.get("structuredContent") {
        details["structured_content"] = structured.clone();
    }
    ToolOutput {
        content: project(tool, blocks, is_error),
        is_error,
        details: Some(details),
    }
}

/// Text-like blocks are joined by newlines; images split those runs and keep
/// their position.
fn project(tool: &str, blocks: &[Value], is_error: bool) -> Vec<ContentBlock> {
    let mut images: Vec<Result<(String, String), &'static str>> = blocks
        .iter()
        .filter(|block| block_type(block) == Some("image"))
        .map(admit_image)
        .collect();
    // One bad image rejects the whole batch, as in the old app: a partial set
    // of screenshots would mislead more than none.
    let rejection = if is_error {
        Some("images in error results are not sent to the model")
    } else if images.len() > MAX_IMAGES {
        Some("too many images in one result")
    } else if images.iter().any(Result::is_err) {
        Some("another image in the same result was invalid")
    } else {
        None
    };
    if let Some(reason) = rejection {
        for image in &mut images {
            if image.is_ok() || is_error {
                *image = Err(reason);
            }
        }
    }

    let mut images = images.into_iter();
    let mut out = Vec::new();
    let mut text: Vec<String> = Vec::new();
    for block in blocks {
        match block_type(block) {
            None if !block.is_object() => {
                text.push("[unsupported MCP content block: expected an object]".into());
            }
            Some("text") => {
                if let Some(value) = block.get("text").and_then(Value::as_str) {
                    text.push(value.to_string());
                }
            }
            Some("image") => match images.next() {
                Some(Ok((media_type, data))) => {
                    flush(&mut out, &mut text);
                    out.push(ContentBlock::Image { media_type, data });
                }
                Some(Err(reason)) => text.push(format!(
                    "[image unavailable: {}; {reason}]",
                    mime_type(block)
                )),
                None => {}
            },
            Some("resource_link") => {
                let field = |key| block.get(key).and_then(Value::as_str);
                text.push(match (field("name"), field("uri")) {
                    (Some(name), Some(uri)) => format!("Resource link: {name} ({uri})"),
                    _ => "[resource link unavailable: the MCP block is missing its name or URI]"
                        .into(),
                });
            }
            Some("audio") => {
                text.push(format!("[audio result unsupported: {}]", mime_type(block)))
            }
            Some("resource") => text.push("[embedded resource unsupported]".into()),
            other => text.push(format!(
                "[unsupported MCP content type: {}]",
                other.unwrap_or("missing")
            )),
        }
    }
    flush(&mut out, &mut text);
    if out.is_empty() {
        out.push(ContentBlock::text(format!(
            "({tool} returned no model-visible content)"
        )));
    }
    out
}

fn flush(out: &mut Vec<ContentBlock>, text: &mut Vec<String>) {
    if !text.is_empty() {
        out.push(ContentBlock::text(text.join("\n")));
        text.clear();
    }
}

fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

fn mime_type(block: &Value) -> &str {
    block
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("unknown media type")
}

/// An image the provider would reject must never enter the history: it would
/// make every later request of the conversation fail.
fn admit_image(block: &Value) -> Result<(String, String), &'static str> {
    let media_type = mime_type(block);
    if !matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return Err("the declared media type is not PNG, JPEG, WebP, or GIF");
    }
    let data = block.get("data").and_then(Value::as_str).unwrap_or("");
    if data.len() / 4 * 3 > MAX_IMAGE_BYTES + 2 {
        return Err("the image is larger than 50 MiB");
    }
    // The STANDARD engine accepts only canonical padded base64.
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| "the image data is not canonical base64")?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err("the image is larger than 50 MiB");
    }
    let matches = match media_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        _ => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
    };
    if !matches {
        return Err("the image data does not match the declared media type");
    }
    Ok((media_type.to_string(), data.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> String {
        STANDARD.encode(b"\x89PNG\r\n\x1a\nrest")
    }

    fn texts(output: &ToolOutput) -> Vec<String> {
        output
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.clone(),
                ContentBlock::Image { media_type, .. } => format!("<{media_type}>"),
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    #[test]
    fn images_split_text_runs_and_keep_their_order() {
        let output = tool_output(
            "s",
            "t",
            &json!({"content": [
                {"type": "text", "text": "a"}, {"type": "text", "text": "b"},
                {"type": "image", "mimeType": "image/png", "data": png()},
                {"type": "resource_link", "name": "n", "uri": "file:///x"},
                {"type": "audio", "mimeType": "audio/wav", "data": ""},
                {"type": "resource", "resource": {}},
                {"type": "hologram"}, 7,
            ], "structuredContent": {"k": 1}}),
        );
        assert!(!output.is_error);
        assert_eq!(
            texts(&output),
            [
                "a\nb",
                "<image/png>",
                "Resource link: n (file:///x)\n[audio result unsupported: audio/wav]\n\
                 [embedded resource unsupported]\n[unsupported MCP content type: hologram]\n\
                 [unsupported MCP content block: expected an object]",
            ]
        );
        assert_eq!(output.details.unwrap()["structured_content"]["k"], 1);
    }

    #[test]
    fn one_invalid_image_turns_every_image_into_a_note() {
        for bad in [
            json!({"type": "image", "mimeType": "image/bmp", "data": png()}),
            json!({"type": "image", "mimeType": "image/jpeg", "data": png()}),
            json!({"type": "image", "mimeType": "image/png", "data": "not base64!"}),
            json!({"type": "image", "mimeType": "image/png", "data": ""}),
        ] {
            let output = tool_output(
                "s",
                "t",
                &json!({"content": [{"type": "image", "mimeType": "image/png", "data": png()}, bad]}),
            );
            assert_eq!(output.content.len(), 1, "{output:?}");
            let text = texts(&output).remove(0);
            assert!(
                text.contains("another image in the same result was invalid"),
                "{text}"
            );
        }
    }

    #[test]
    fn error_results_are_text_only() {
        let output = tool_output(
            "s",
            "t",
            &json!({"isError": true, "content": [
                {"type": "text", "text": "boom"},
                {"type": "image", "mimeType": "image/png", "data": png()},
            ]}),
        );
        assert!(output.is_error);
        assert_eq!(output.content.len(), 1);
        assert!(texts(&output)[0].starts_with("boom\n[image unavailable: image/png;"));
    }

    #[test]
    fn empty_results_say_so() {
        let output = tool_output("s", "t", &json!({"content": []}));
        assert_eq!(texts(&output), ["(t returned no model-visible content)"]);
    }
}
