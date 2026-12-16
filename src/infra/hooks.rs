use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
};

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
    // A linked file, as dotfiles keep one, is written where it points, so the link stays.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mode = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode());
    let mut config = record::load_json::<Value>(path)
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| json!({}));
    let changed = register(&mut config, handler)
        .ok_or_else(|| format!("{}: invalid hooks config", path.display()))?;
    if changed {
        record::save_json(path, &config, JsonLayout::TwoSpacesAndNewline)
            .map_err(|error| error.to_string())?;
        // The file is shared with the apps that read it, so it keeps the access it had.
        if let Some(mode) = mode {
            fs::set_permissions(path, Permissions::from_mode(mode))
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn linked_file_is_written_where_it_points_and_keeps_its_access() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("dotfiles/settings.json");
        let link = directory.path().join("settings.json");
        record::save_json(&target, &json!({}), JsonLayout::TwoSpacesAndNewline)
            .expect("write settings");
        fs::set_permissions(&target, Permissions::from_mode(0o644)).expect("set access");
        symlink(&target, &link).expect("link settings");

        install(
            &link,
            &Handler {
                matcher: "m",
                entry: json!({"command": "c"}),
                is_ours: &|_| false,
            },
        )
        .expect("install");

        assert!(fs::symlink_metadata(&link).expect("read link").is_symlink());
        let written: Value = record::load_required_json(&target).expect("read settings");
        assert_eq!(written["hooks"]["PreToolUse"][0]["matcher"], "m");
        let mode = fs::metadata(&target)
            .expect("read access")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }
}
