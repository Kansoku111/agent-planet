//! **The list of everything that is not implemented yet.** Every method the UI calls has either a
//! real handler in its feature's module or one row in [`STUBS`]. When a feature implements a
//! method, delete its row: registering a name twice panics, so this list cannot go stale.
//!
//! A stub must not break the screen and must not claim something happened that did not.

use anyhow::bail;
use serde_json::Value;

use super::Router;

#[derive(Clone, Copy, Debug)]
pub enum Stub {
    /// Does nothing; the UI takes the `null` result as "nothing happened".
    Nothing,
    /// A read, answered with empty data in the shape its caller reads.
    Empty(fn() -> Value),
    /// For callers that would report success ("saved", "deleted"), drop what the user typed, or
    /// crash on any successful reply: the request fails, and the UI shows why where the user acted.
    Unavailable,
}

use Stub::{Empty, Nothing, Unavailable};

pub const STUBS: &[(&str, Stub)] = &[
    // Task presets.
    ("preset.inspect", Unavailable),
    ("preset.create", Unavailable),
    ("preset.get", Nothing),
    ("preset.evidence", Nothing),
    ("preset.stop", Nothing),
    ("preset.resume", Nothing),
    ("preset.message", Unavailable),
    ("preset.deliver", Nothing),
];

pub fn register(router: &mut Router) {
    for &(method, stub) in STUBS {
        router.add(method, move |_, _| async move {
            match stub {
                Nothing => Ok(Value::Null),
                Empty(reply) => Ok(reply()),
                Unavailable => {
                    bail!("この機能はまだ移していません（{method}）")
                }
            }
        });
    }
}
