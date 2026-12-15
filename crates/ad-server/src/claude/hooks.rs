//! Where a Claude Code task's hooks report (the old server/http-routes.js). Only the process
//! the app started knows its secret.

use ad_claude::hook_client::{HOOK_PATH, QUESTION_PATH};
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::server::Site;

/// The old app's limits.
const HOOK_MAX: usize = 256 * 1024;
const QUESTION_MAX: usize = 1024 * 1024;

pub fn is_hook_path(path: &str) -> bool {
    path == HOOK_PATH || path == QUESTION_PATH
}

pub async fn handle(site: &Site, request: Request) -> Response {
    let question = request.uri().path() == QUESTION_PATH;
    if request.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let max = if question { QUESTION_MAX } else { HOOK_MAX };
    let Ok(body) = to_bytes(request.into_body(), max).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let report: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let text = |name: &str| report[name].as_str().unwrap_or("");
    let claude = &site.app.claude;
    if !question {
        let accepted = claude.hook(text("id"), text("secret"), &report["event"]);
        if accepted
            && report["event"]["hook_event_name"] == "PreToolUse"
            && site
                .app
                .presets
                .handing_off(crate::presets::model::SourceKind::Terminal, text("id"))
        {
            return axum::Json(json!({"deny":true})).into_response();
        }
        if accepted
            && report["event"]["hook_event_name"] == "UserPromptSubmit"
            && report["event"]["local_command"] != true
            && let Some(context) = claude.take_handoff_context(text("id"))
        {
            return axum::Json(json!({ "context": context })).into_response();
        }
        let status = if accepted {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::FORBIDDEN
        };
        return status.into_response();
    }
    // AskUserQuestion: the reply waits for the answer given in chat. Claude Code ends the hook
    // when the question is answered or cancelled in its own dialog; the connection then closes,
    // this future is dropped, and the ticket gives the question up.
    let Some(ticket) = claude.ask_question(text("id"), text("secret"), &report["input"]) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let decision = tokio::select! {
        decision = ticket.wait() => decision,
        // The server is closing: Claude Code's own dialog takes over.
        _ = site.app.shutdown.cancelled() => None,
    };
    match decision {
        Some(decision) => {
            let mut response =
                Response::new(Body::from(json!({ "decision": decision }).to_string()));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
        None => StatusCode::NO_CONTENT.into_response(),
    }
}
