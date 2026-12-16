use std::path::Path;

use serde_json::{Value, json};

use super::record::{self, JsonLayout};

// The tool Codex and the harnexus link for Claude both name send_message_to_thread.
pub(crate) const SEND_TO_THREAD: &str = "^mcp__.*__send_message_to_thread$";

// A PreToolUse handler, kept once in a hooks file that Codex's hooks.json and Claude Code's settings.json share the shape of.
pub(crate) struct Handler<'hook> {
    pub(crate) matcher: &'hook str,
    pub(crate) entry: Value,
    // Tells this program's earlier entry from another program's, so a reinstall replaces it.
    pub(crate) is_ours: &'hook dyn Fn(&Value) -> bool,
}

pub(crate) fn install(path: &Path, handler: &Handler<'_>) -> Result<(), String> {
    let mut config = record::load_json::<Value>(path)
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| json!({}));
    let changed = register(&mut config, handler)
        .ok_or_else(|| format!("{}: invalid hooks config", path.display()))?;
    if changed {
        record::save_json(path, &config, JsonLayout::TwoSpacesAndNewline)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

// The answer Codex and Claude Code both take as a refusal of the call.
pub(crate) fn denial(reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        },
    })
}

pub(crate) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn register(config: &mut Value, handler: &Handler<'_>) -> Option<bool> {
    let groups = config
        .as_object_mut()?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()?
        .entry("PreToolUse")
        .or_insert_with(|| json!([]))
        .as_array_mut()?;
    for group in groups
        .iter_mut()
        .filter(|group| group["matcher"] == handler.matcher)
    {
        let handlers = group.get_mut("hooks")?.as_array_mut()?;
        if let Some(existing) = handlers.iter_mut().find(|entry| (handler.is_ours)(entry)) {
            if *existing == handler.entry {
                return Some(false);
            }
            existing.clone_from(&handler.entry);
            return Some(true);
        }
    }
    groups.push(json!({ "matcher": handler.matcher, "hooks": [handler.entry] }));
    Some(true)
}
