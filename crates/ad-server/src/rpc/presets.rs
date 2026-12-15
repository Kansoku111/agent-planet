//! Task presets (delegation and independent review). The work is in
//! [`crate::presets`]; these read the requests.
//!
//! As in the old app, none of them is limited to this PC (docs/spec/protocol.md §1.4).
//! Claude's sign-in must be confirmed all the same.

use serde::Deserialize;
use serde_json::Value;

use super::{Ctx, Reply, Router, parse};
use crate::presets::StartRequest;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Params {
    run_id: String,
    source: Value,
    kind: String,
    index: Option<u64>,
    text: String,
}

async fn create(ctx: Ctx, params: Value) -> Reply {
    let confirmation = super::teams::confirmation(&params["authConfirmation"])?;
    let mut request: StartRequest = parse(params)?;
    request.auth = confirmation;
    ctx.app.presets.create(request).await
}

pub fn register(router: &mut Router) {
    router.add("handoff.create", |ctx: Ctx, params| async move {
        ctx.app.presets.handoff(parse(params)?).await
    });
    router.add("handoff.get", |ctx: Ctx, params| async move {
        ctx.app
            .presets
            .handoff_text(parse(params["source"].clone())?)
    });
    router.add("preset.inspect", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.presets.inspect(&request.source)
    });
    router.add("preset.create", create);
    router.add("preset.get", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.presets.get(&request.run_id).await
    });
    router.add("preset.evidence", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let presets = &ctx.app.presets;
        presets
            .evidence(&request.run_id, &request.kind, request.index)
            .await
    });
    router.add("preset.stop", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.presets.stop(&request.run_id).await
    });
    router.add("preset.resume", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.presets.resume(&request.run_id).await
    });
    router.add("preset.message", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let presets = &ctx.app.presets;
        presets.message(&request.run_id, &request.text).await
    });
    router.add("preset.deliver", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.presets.deliver(&request.run_id).await
    });
}
