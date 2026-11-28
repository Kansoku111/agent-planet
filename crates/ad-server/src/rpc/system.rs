//! Actions on this PC.

use serde_json::Value;

use super::Router;
use crate::browser;

pub fn register(router: &mut Router) {
    // The window's links open in the user's own browser, not in the app window.
    router.add("system.openUrl", |_, params| async move {
        if let Some(url) = params.get("url").and_then(Value::as_str) {
            browser::open_external(url)?;
        }
        Ok(Value::Null)
    });
}
