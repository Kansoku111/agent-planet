mod common;

use ad_core::{ContentBlock, PermissionMode};
use ad_tools::{EditTool, LsTool, ReadTool, WriteTool};
use base64::Engine as _;
use common::*;
use serde_json::json;

// ------------------------------------------------------------------ read

#[tokio::test]
async fn read_numbers_lines_in_the_dsh_envelope() {
    let ws = Workspace::new();
    let path = ws.file("a.txt", "\u{feff}one\r\ntwo\n\nfour\n");
    let output = ws.run(&ReadTool, json!({ "file_path": "a.txt" })).await;
    assert_eq!(
        ok(&output),
        format!(
            "<path>{}</path>\n<type>file</type>\n<content>\n1: one\n2: two\n3: \n4: four\n\n(End of file - total 4 lines)\n</content>",
            path.display()
        )
    );
    let details = output.details.unwrap();
    assert_eq!(details["totalLines"], 4);
    assert_eq!(details["lang"], "txt");
}

#[tokio::test]
async fn read_pages_through_a_long_file() {
    let ws = Workspace::new();
    ws.file(
        "long.txt",
        (1..=4500).map(|n| format!("row {n}\n")).collect::<String>(),
    );
    let first = ws.run(&ReadTool, json!({ "file_path": "long.txt" })).await;
    assert!(ok(&first).contains(
        "2000: row 2000\n\n(Showing lines 1-2000 of 4500. Use offset=2001 to continue.)"
    ));
    assert!(!ok(&first).contains("row 2001"));

    let window = ws
        .run(
            &ReadTool,
            json!({ "file_path": "long.txt", "offset": 4499, "limit": 10 }),
        )
        .await;
    assert!(
        ok(&window).contains(
            "<content>\n4499: row 4499\n4500: row 4500\n\n(End of file - total 4500 lines)"
        )
    );

    let past = ws
        .run(
            &ReadTool,
            json!({ "file_path": "long.txt", "offset": 4501 }),
        )
        .await;
    assert!(
        err(&past).starts_with("Error: offset 4501 is out of range for"),
        "{}",
        text(&past)
    );

    let too_many = ws
        .run(
            &ReadTool,
            json!({ "file_path": "long.txt", "limit": 10_000 }),
        )
        .await;
    assert_eq!(
        err(&too_many),
        "Error: invalid arguments: limit must be less than or equal to 2000"
    );
    let zero = ws
        .run(&ReadTool, json!({ "file_path": "long.txt", "offset": 0 }))
        .await;
    assert_eq!(
        err(&zero),
        "Error: invalid arguments: offset must be a positive integer"
    );
}

#[tokio::test]
async fn read_bounds_line_length_and_total_bytes() {
    let ws = Workspace::new();
    ws.file("wide.txt", format!("{}\nshort\n", "あ".repeat(5000)));
    let wide = ws.run(&ReadTool, json!({ "file_path": "wide.txt" })).await;
    let expected = format!(
        "1: {}... (line truncated to 2000 chars)\n2: short\n",
        "あ".repeat(2000)
    );
    assert!(ok(&wide).contains(&expected));

    // 100 lines of 1000 bytes pass the 50 KiB cap long before the line cap.
    ws.file("heavy.txt", format!("{}\n", "x".repeat(1000)).repeat(100));
    let heavy = ws.run(&ReadTool, json!({ "file_path": "heavy.txt" })).await;
    assert!(ok(&heavy).contains("(Output capped. Showing lines 1-51. Use offset=52 to continue.)"));
}

#[tokio::test]
async fn read_streams_a_file_larger_than_its_buffers() {
    let ws = Workspace::new();
    // One 3 MB line between two short ones, with multi-byte characters that
    // straddle read chunks.
    ws.file(
        "huge.txt",
        format!("first\n{}\nlast", "漢".repeat(1_000_000)),
    );
    let output = ws.run(&ReadTool, json!({ "file_path": "huge.txt" })).await;
    assert!(ok(&output).contains("1: first\n"));
    assert!(ok(&output).contains("3: last\n\n(End of file - total 3 lines)"));
    assert!(ok(&output).len() < 10_000);
}

#[tokio::test]
async fn read_explains_what_it_cannot_read() {
    let ws = Workspace::new();
    ws.file("empty.txt", "");
    ws.file("bin.dat", b"ab\0cd");
    ws.file("latin1.txt", b"caf\xe9\n");
    std::fs::create_dir(ws.cwd.join("dir")).unwrap();

    let empty = ws.run(&ReadTool, json!({ "file_path": "empty.txt" })).await;
    assert!(ok(&empty).contains("<content>\n(End of file - total 0 lines)\n</content>"));
    for (name, reason) in [
        ("bin.dat", "binary file"),
        ("latin1.txt", "invalid UTF-8 text"),
        ("missing.txt", "not found"),
        ("dir", "not a regular file"),
    ] {
        let output = ws.run(&ReadTool, json!({ "file_path": name })).await;
        let message = err(&output);
        assert!(message.starts_with("Error: cannot read \""), "{message}");
        assert!(message.ends_with(reason), "{message}");
    }
    let blank = ws.run(&ReadTool, json!({ "file_path": "  " })).await;
    assert_eq!(
        err(&blank),
        "Error: invalid arguments: file_path must be a non-empty string"
    );
    let none = ws.run(&ReadTool, json!({})).await;
    assert_eq!(
        err(&none),
        "Error: invalid arguments: file_path is required"
    );
}

#[tokio::test]
async fn read_may_look_outside_the_workspace_in_every_mode() {
    let ws = Workspace::new();
    let secret = ws.outside.join("note.txt");
    std::fs::write(&secret, "visible\n").unwrap();
    for mode in [PermissionMode::ReadOnly, PermissionMode::WorkspaceWrite] {
        let output = run(&ReadTool, json!({ "file_path": secret }), &ws.ctx(mode)).await;
        assert!(ok(&output).contains("1: visible"));
    }
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let picture = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 7])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn image_block(output: &ad_core::ToolOutput) -> (&str, Vec<u8>) {
    let ContentBlock::Image { media_type, data } = &output.content[1] else {
        panic!("no image block")
    };
    (
        media_type,
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
    )
}

#[tokio::test]
async fn read_returns_a_small_image_unchanged() {
    let ws = Workspace::new();
    let bytes = png(12, 8);
    // Recognized by its signature, whatever it is called.
    ws.file("shot.bin", &bytes);
    let output = ws.run(&ReadTool, json!({ "file_path": "shot.bin" })).await;
    assert!(ok(&output).contains(&format!(
        "<type>image</type>\n<content>\nimage/png image, 12x8 px, {} bytes\n</content>",
        bytes.len()
    )));
    let (media_type, data) = image_block(&output);
    assert_eq!(media_type, "image/png");
    assert_eq!(data, bytes);
}

#[tokio::test]
async fn read_downscales_an_image_too_large_for_a_request() {
    let ws = Workspace::new();
    ws.file("big.png", png(5000, 2500));
    let output = ws.run(&ReadTool, json!({ "file_path": "big.png" })).await;
    let message = ok(&output);
    assert!(
        message.contains("(downscaled from 5000x2500 px; multiply coordinates by 1.73 to locate"),
        "{message}"
    );
    let (_, data) = image_block(&output);
    let picture = image::load_from_memory(&data).unwrap();
    assert!(u64::from(picture.width()) * u64::from(picture.height()) <= 2048 * 2048);
    assert_eq!(picture.width() / picture.height(), 2);
}

#[tokio::test]
async fn read_sends_a_gif_as_the_png_of_its_first_frame() {
    let ws = Workspace::new();
    let mut gif = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        6,
        4,
        image::Rgba([9, 8, 7, 255]),
    ))
    .write_to(&mut gif, image::ImageFormat::Gif)
    .unwrap();
    ws.file("anim.gif", gif.into_inner());
    let output = ws.run(&ReadTool, json!({ "file_path": "anim.gif" })).await;
    assert!(ok(&output).contains("image/png image, 6x4 px"));
    assert!(!ok(&output).contains("downscaled"));
    let (media_type, data) = image_block(&output);
    assert_eq!(media_type, "image/png");
    assert!(data.starts_with(b"\x89PNG"));
}

#[tokio::test]
async fn read_never_sends_a_broken_image() {
    let ws = Workspace::new();
    let mut bytes = png(64, 64);
    bytes.truncate(40);
    ws.file("cut.png", bytes);
    let output = ws.run(&ReadTool, json!({ "file_path": "cut.png" })).await;
    assert!(err(&output).contains("do not decode as a supported PNG/JPEG/WebP/GIF image"));
    assert_eq!(output.content.len(), 1);
}

// ------------------------------------------------------------------ write

#[tokio::test]
async fn write_creates_then_updates_with_a_diff() {
    let ws = Workspace::new();
    let created = ws
        .run(
            &WriteTool,
            json!({ "file_path": "deep/er/new.txt", "content": "a\nb\n" }),
        )
        .await;
    let path = ws.cwd.join("deep").join("er").join("new.txt");
    assert_eq!(
        ok(&created),
        format!(
            "<path>{}</path>\n<type>file</type>\n<content>\nCreated file\n</content>",
            path.display()
        )
    );
    let details = created.details.unwrap();
    assert_eq!(details["operation"], "create");
    assert_eq!(details["diffs"], json!([]));
    assert_eq!(ws.text("deep/er/new.txt"), "a\nb\n");

    let updated = ws
        .run(
            &WriteTool,
            json!({ "file_path": "deep/er/new.txt", "content": "a\r\nB\r\n" }),
        )
        .await;
    assert!(ok(&updated).contains("Updated file"));
    let details = updated.details.unwrap();
    assert_eq!(details["operation"], "update");
    assert_eq!(details["diffs"][0]["oldText"], "a\nb");
    assert_eq!(details["diffs"][0]["newText"], "a\nB");
    // The content is written exactly as given.
    assert_eq!(ws.text("deep/er/new.txt"), "a\r\nB\r\n");

    let emptied = ws
        .run(
            &WriteTool,
            json!({ "file_path": "deep/er/new.txt", "content": "" }),
        )
        .await;
    ok(&emptied);
    assert_eq!(ws.text("deep/er/new.txt"), "");
    // No temporary files are left behind.
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
}

#[tokio::test]
async fn write_refuses_directories_and_paths_through_files() {
    let ws = Workspace::new();
    ws.file("plain.txt", "x");
    std::fs::create_dir(ws.cwd.join("dir")).unwrap();
    let dir = ws
        .run(&WriteTool, json!({ "file_path": "dir", "content": "y" }))
        .await;
    assert!(err(&dir).contains("not a regular file"));
    let through = ws
        .run(
            &WriteTool,
            json!({ "file_path": "plain.txt/child", "content": "y" }),
        )
        .await;
    assert!(
        err(&through).contains("a parent path segment is not a directory"),
        "{}",
        text(&through)
    );
    let no_content = ws.run(&WriteTool, json!({ "file_path": "n.txt" })).await;
    assert_eq!(
        err(&no_content),
        "Error: invalid arguments: content is required"
    );
}

#[tokio::test]
async fn write_leaves_a_read_only_file_alone() {
    let ws = Workspace::new();
    let path = ws.file("locked.txt", "keep");
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions.clone()).unwrap();
    let output = ws
        .run(
            &WriteTool,
            json!({ "file_path": "locked.txt", "content": "gone" }),
        )
        .await;
    assert!(err(&output).contains("read-only"));
    assert_eq!(ws.text("locked.txt"), "keep");
    assert_eq!(std::fs::read_dir(&ws.cwd).unwrap().count(), 1);
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&path, permissions).unwrap();
}

#[tokio::test]
async fn read_only_mode_refuses_every_change() {
    let ws = Workspace::new();
    ws.file("a.txt", "old");
    let ctx = ws.ctx(PermissionMode::ReadOnly);
    for output in [
        run(
            &WriteTool,
            json!({ "file_path": "a.txt", "content": "new" }),
            &ctx,
        )
        .await,
        run(
            &WriteTool,
            json!({ "file_path": "b.txt", "content": "new" }),
            &ctx,
        )
        .await,
        run(
            &EditTool,
            json!({ "file_path": "a.txt", "old_string": "old", "new_string": "new" }),
            &ctx,
        )
        .await,
    ] {
        assert!(
            err(&output).starts_with("Error: [sandbox: file access denied under read-only mode]")
        );
    }
    assert_eq!(ws.text("a.txt"), "old");
    assert!(!ws.cwd.join("b.txt").exists());
}

#[tokio::test]
async fn workspace_write_stays_inside_the_workspace() {
    let ws = Workspace::new();
    let ctx = ws.ctx(PermissionMode::WorkspaceWrite);
    let inside = run(
        &WriteTool,
        json!({ "file_path": "sub/ok.txt", "content": "1" }),
        &ctx,
    )
    .await;
    ok(&inside);
    let absolute = run(
        &WriteTool,
        json!({ "file_path": ws.cwd.join("ok2.txt"), "content": "1" }),
        &ctx,
    )
    .await;
    ok(&absolute);
    let roundabout = run(
        &WriteTool,
        json!({ "file_path": "../work/ok3.txt", "content": "1" }),
        &ctx,
    )
    .await;
    ok(&roundabout);

    // A sibling whose name merely starts like the workspace is outside too.
    let sibling = format!("{}-evil/x.txt", ws.cwd.display());
    for escape in [
        "../outside/x.txt".to_string(),
        "sub/../../outside/x.txt".to_string(),
        ws.outside.join("x.txt").display().to_string(),
        sibling,
    ] {
        let output = run(
            &WriteTool,
            json!({ "file_path": escape, "content": "1" }),
            &ctx,
        )
        .await;
        assert!(
            err(&output)
                .starts_with("Error: [sandbox: file access denied under workspace-write mode]"),
            "{escape}: {}",
            text(&output)
        );
    }
    assert_eq!(std::fs::read_dir(&ws.outside).unwrap().count(), 0);
    assert!(!ws.root.path().join("work-evil").exists());
}

#[tokio::test]
async fn workspace_write_follows_links_before_deciding() {
    let ws = Workspace::new();
    std::fs::write(ws.outside.join("victim.txt"), "safe").unwrap();
    link_dir(&ws.cwd.join("door"), &ws.outside);
    let ctx = ws.ctx(PermissionMode::WorkspaceWrite);
    for (tool_args, edit) in [
        (
            json!({ "file_path": "door/new.txt", "content": "1" }),
            false,
        ),
        (
            json!({ "file_path": "door/a/b/new.txt", "content": "1" }),
            false,
        ),
        (
            json!({ "file_path": "door/victim.txt", "content": "1" }),
            false,
        ),
        (
            json!({ "file_path": "door/victim.txt", "old_string": "safe", "new_string": "x" }),
            true,
        ),
    ] {
        let output = if edit {
            run(&EditTool, tool_args, &ctx).await
        } else {
            run(&WriteTool, tool_args, &ctx).await
        };
        assert!(
            err(&output).contains("workspace-write mode"),
            "{}",
            text(&output)
        );
    }
    assert_eq!(
        std::fs::read_to_string(ws.outside.join("victim.txt")).unwrap(),
        "safe"
    );
    assert_eq!(std::fs::read_dir(&ws.outside).unwrap().count(), 1);

    // A link that stays inside is fine, and so is a workspace reached by a link.
    std::fs::create_dir(ws.cwd.join("real")).unwrap();
    link_dir(&ws.cwd.join("alias"), &ws.cwd.join("real"));
    ok(&run(
        &WriteTool,
        json!({ "file_path": "alias/in.txt", "content": "1" }),
        &ctx,
    )
    .await);
    assert!(ws.cwd.join("real/in.txt").exists());

    let entrance = ws.root.path().join("entrance");
    link_dir(&entrance, &ws.cwd);
    let runner = std::sync::Arc::new(FakeRunner::default());
    let linked = context(&entrance, PermissionMode::WorkspaceWrite, runner);
    ok(&run(
        &WriteTool,
        json!({ "file_path": "via-link.txt", "content": "1" }),
        &linked,
    )
    .await);
    assert!(ws.cwd.join("via-link.txt").exists());
}

#[tokio::test]
async fn workspace_write_is_not_fooled_by_a_dangling_link() {
    let ws = Workspace::new();
    let target = ws.outside.join("not-yet");
    // The link points at a folder that does not exist yet.
    std::fs::create_dir(&target).unwrap();
    link_dir(&ws.cwd.join("trap"), &target);
    std::fs::remove_dir(&target).unwrap();
    let ctx = ws.ctx(PermissionMode::WorkspaceWrite);
    for path in ["trap", "trap/file.txt"] {
        let output = run(
            &WriteTool,
            json!({ "file_path": path, "content": "1" }),
            &ctx,
        )
        .await;
        assert!(
            err(&output).contains("workspace-write mode"),
            "{}",
            text(&output)
        );
    }
    assert!(!target.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_write_is_not_fooled_by_a_dangling_file_link() {
    let ws = Workspace::new();
    std::os::unix::fs::symlink(ws.outside.join("later.txt"), ws.cwd.join("trap.txt")).unwrap();
    let ctx = ws.ctx(PermissionMode::WorkspaceWrite);
    let output = run(
        &WriteTool,
        json!({ "file_path": "trap.txt", "content": "1" }),
        &ctx,
    )
    .await;
    assert!(err(&output).contains("workspace-write mode"));
    assert!(!ws.outside.join("later.txt").exists());
}

#[tokio::test]
async fn a_hard_link_cannot_carry_a_change_outside() {
    let ws = Workspace::new();
    let outside = ws.outside.join("original.txt");
    std::fs::write(&outside, "original").unwrap();
    std::fs::hard_link(&outside, ws.cwd.join("twin.txt")).unwrap();
    let ctx = ws.ctx(PermissionMode::WorkspaceWrite);
    ok(&run(
        &WriteTool,
        json!({ "file_path": "twin.txt", "content": "changed" }),
        &ctx,
    )
    .await);
    assert_eq!(ws.text("twin.txt"), "changed");
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "original");
}

// ------------------------------------------------------------------ edit

#[tokio::test]
async fn edit_replaces_one_exact_match_and_reports_the_diff() {
    let ws = Workspace::new();
    let path = ws.file("code.rs", "fn a() {}\nfn b() {}\n");
    let output = ws
        .run(&EditTool, json!({ "file_path": "code.rs", "old_string": "fn b() {}", "new_string": "fn b() { a() }" }))
        .await;
    assert_eq!(
        ok(&output),
        format!("The file {} has been updated successfully.", path.display())
    );
    assert_eq!(ws.text("code.rs"), "fn a() {}\nfn b() { a() }\n");
    let details = output.details.unwrap();
    assert_eq!(details["path"], path.display().to_string());
    assert_eq!(details["diffs"][0]["oldText"], "fn a() {}\nfn b() {}");
    assert_eq!(details["diffs"][0]["newText"], "fn a() {}\nfn b() { a() }");

    let deleted = ws
        .run(
            &EditTool,
            json!({ "file_path": "code.rs", "old_string": "fn a() {}\n", "new_string": "" }),
        )
        .await;
    ok(&deleted);
    assert_eq!(ws.text("code.rs"), "fn b() { a() }\n");
}

#[tokio::test]
async fn edit_requires_a_unique_match_unless_replacing_all() {
    let ws = Workspace::new();
    ws.file("v.txt", "x = 1\ny = 1\nz = 1\n");
    let ambiguous = ws
        .run(
            &EditTool,
            json!({ "file_path": "v.txt", "old_string": "= 1", "new_string": "= 2" }),
        )
        .await;
    let message = err(&ambiguous);
    assert!(
        message.contains("old_string matched 3 times in"),
        "{message}"
    );
    assert!(
        message.contains("provide a more specific old_string or set replace_all to true"),
        "{message}"
    );
    assert!(
        message.contains("(matches start at lines 1, 2, 3)"),
        "{message}"
    );
    assert_eq!(ws.text("v.txt"), "x = 1\ny = 1\nz = 1\n");

    let all = ws
        .run(&EditTool, json!({ "file_path": "v.txt", "old_string": "= 1", "new_string": "= 2", "replace_all": true }))
        .await;
    assert!(ok(&all).ends_with("has been updated. All occurrences were successfully replaced."));
    assert_eq!(ws.text("v.txt"), "x = 2\ny = 2\nz = 2\n");
}

#[tokio::test]
async fn edit_counts_overlapping_matches_as_more_than_one() {
    let ws = Workspace::new();
    for (name, text, old) in [("blank.txt", "\n\n\n", "\n\n"), ("a.txt", "aaa", "aa")] {
        ws.file(name, text);
        let refused = ws
            .run(
                &EditTool,
                json!({ "file_path": name, "old_string": old, "new_string": "b" }),
            )
            .await;
        let message = err(&refused);
        assert!(
            message.contains("old_string matched 2 times in"),
            "{name}: {message}"
        );
        assert_eq!(ws.text(name), text, "{name}");
    }
    // One match, even next to a partial one, is still one.
    ws.file("one.txt", "aab");
    let edited = ws
        .run(
            &EditTool,
            json!({ "file_path": "one.txt", "old_string": "ab", "new_string": "c" }),
        )
        .await;
    ok(&edited);
    assert_eq!(ws.text("one.txt"), "ac");
}

#[tokio::test]
async fn edit_failures_say_what_to_fix() {
    let ws = Workspace::new();
    ws.file("a.py", "def f():\n    return 1\n");
    ws.file("bin.dat", b"a\0b");

    let numbered = ws
        .run(&EditTool, json!({ "file_path": "a.py", "old_string": "1: def f():\n2:     return 1", "new_string": "x" }))
        .await;
    assert!(err(&numbered).contains("old_string was not found in"));
    assert!(
        text(&numbered).contains("numbers that read adds"),
        "{}",
        text(&numbered)
    );

    let indented = ws
        .run(
            &EditTool,
            json!({ "file_path": "a.py", "old_string": "def f():\n  return 1", "new_string": "x" }),
        )
        .await;
    assert!(
        err(&indented).contains("the text at line 1 differs only in whitespace"),
        "{}",
        text(&indented)
    );

    let absent = ws
        .run(
            &EditTool,
            json!({ "file_path": "a.py", "old_string": "class G", "new_string": "x" }),
        )
        .await;
    assert!(err(&absent).contains("read the file again"));

    for (arguments, expected) in [
        (
            json!({ "file_path": "a.py", "old_string": "", "new_string": "x" }),
            "old_string must be a non-empty string",
        ),
        (
            json!({ "file_path": "a.py", "old_string": "x", "new_string": "x" }),
            "old_string and new_string must differ",
        ),
        (
            json!({ "file_path": "a.py", "old_string": "x" }),
            "new_string is required",
        ),
        (
            json!({ "file_path": "no.py", "old_string": "x", "new_string": "y" }),
            "not found",
        ),
        (
            json!({ "file_path": "bin.dat", "old_string": "a", "new_string": "y" }),
            "binary file",
        ),
    ] {
        let output = ws.run(&EditTool, arguments).await;
        assert!(err(&output).contains(expected), "{}", text(&output));
    }
    assert_eq!(ws.text("a.py"), "def f():\n    return 1\n");
}

#[tokio::test]
async fn edit_keeps_line_endings_and_the_byte_order_mark() {
    let ws = Workspace::new();
    ws.file("win.txt", "\u{feff}one\r\ntwo\r\nthree\r\n");
    // The model writes LF; the file stays CRLF.
    let output = ws
        .run(
            &EditTool,
            json!({ "file_path": "win.txt", "old_string": "one\ntwo", "new_string": "1\n2\n2b" }),
        )
        .await;
    ok(&output);
    assert_eq!(ws.text("win.txt"), "\u{feff}1\r\n2\r\n2b\r\nthree\r\n");

    // In a mixed file, lines outside the match keep exactly their own endings.
    ws.file("mixed.txt", "a\r\nb\r\nc\nd\r\n");
    ok(&ws
        .run(
            &EditTool,
            json!({ "file_path": "mixed.txt", "old_string": "b", "new_string": "B" }),
        )
        .await);
    assert_eq!(ws.text("mixed.txt"), "a\r\nB\r\nc\nd\r\n");

    // A match that starts at a line break takes the whole CRLF with it.
    ws.file("start.txt", "a\r\nb\r\n");
    ok(&ws
        .run(
            &EditTool,
            json!({ "file_path": "start.txt", "old_string": "\nb", "new_string": "" }),
        )
        .await);
    assert_eq!(ws.text("start.txt"), "a\r\n");

    ws.file("unix.txt", "a\nb\n");
    ok(&ws
        .run(
            &EditTool,
            json!({ "file_path": "unix.txt", "old_string": "a\r\nb", "new_string": "c\r\nd" }),
        )
        .await);
    assert_eq!(ws.text("unix.txt"), "c\nd\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_edits_of_one_file_all_land() {
    let ws = std::sync::Arc::new(Workspace::new());
    ws.file(
        "shared.txt",
        (0..24).map(|n| format!("slot{n};\n")).collect::<String>(),
    );
    let tasks: Vec<_> = (0..24)
        .map(|n| {
            let ws = ws.clone();
            tokio::spawn(async move {
                let arguments = json!({ "file_path": "shared.txt", "old_string": format!("slot{n};"), "new_string": format!("done{n};") });
                ok(&ws.run(&EditTool, arguments).await);
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(
        ws.text("shared.txt"),
        (0..24).map(|n| format!("done{n};\n")).collect::<String>()
    );
}

#[tokio::test]
async fn a_cancelled_call_changes_nothing() {
    let ws = Workspace::new();
    let cancel = ad_core::CancellationToken::new();
    cancel.cancel();
    let output = ad_core::Tool::execute(
        &WriteTool,
        "call",
        json!({ "file_path": "never.txt", "content": "x" }),
        &ws.ctx(PermissionMode::FullAccess),
        cancel,
        None,
    )
    .await;
    assert_eq!(err(&output), "Error: tool call aborted");
    assert!(!ws.cwd.join("never.txt").exists());
    assert_eq!(std::fs::read_dir(&ws.cwd).unwrap().count(), 0);
}

// ------------------------------------------------------------------ ls

#[tokio::test]
async fn ls_lists_one_level_sorted_with_directories_marked() {
    let ws = Workspace::new();
    ws.file("b.txt", "");
    ws.file("A.txt", "");
    ws.file(".hidden", "");
    ws.file("src/deep/file.rs", "");
    let output = ws.run(&LsTool, json!({})).await;
    assert_eq!(
        ok(&output),
        format!(
            "<path>{}</path>\n<type>directory</type>\n<content>\n.hidden\nA.txt\nb.txt\nsrc/\n\n(4 entries)\n</content>",
            ws.cwd.display()
        )
    );
    let limited = ws.run(&LsTool, json!({ "limit": 2 })).await;
    assert!(ok(&limited).contains(".hidden\nA.txt\n\n(Showing 2 of 4 entries."));
    assert_eq!(limited.details.unwrap()["truncated"], true);

    std::fs::create_dir(ws.cwd.join("none")).unwrap();
    assert!(
        ok(&ws.run(&LsTool, json!({ "path": "none" })).await)
            .contains("<content>\n(0 entries)\n</content>")
    );
    assert!(err(&ws.run(&LsTool, json!({ "path": "b.txt" })).await).ends_with("not a directory"));
    assert!(err(&ws.run(&LsTool, json!({ "path": "zzz" })).await).ends_with("not found"));
}

// ------------------------------------------------------------------ registry

#[test]
fn the_registry_offers_the_dsh_names_and_argument_names() {
    let tools = ad_tools::builtin_tools();
    let names: Vec<String> = tools.iter().map(|tool| tool.spec().name).collect();
    let shell = if cfg!(windows) { "pwsh" } else { "bash" };
    assert_eq!(
        names,
        ["read", "write", "edit", "ls", "glob", "grep", shell]
    );
    for tool in &tools {
        let spec = tool.spec();
        assert!(!spec.description.is_empty());
        assert_eq!(spec.parameters["type"], "object");
        for required in spec.parameters["required"].as_array().unwrap() {
            let name = required.as_str().unwrap();
            assert!(
                spec.parameters["properties"].get(name).is_some(),
                "{}: {name}",
                spec.name
            );
        }
        assert_eq!(
            tool.mutates(),
            ["write", "edit", shell].contains(&spec.name.as_str()),
            "{}",
            spec.name
        );
        assert_eq!(
            ad_tools::prompt_guidance(&spec.name).is_none(),
            spec.name == "ls"
        );
    }
}
