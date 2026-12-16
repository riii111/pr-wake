use std::{collections::HashSet, path::Path};

use serde_json::{Value, json};

use crate::infra::{
    hooks::{self, Handler, SEND_TO_THREAD},
    watch_record,
};

const LABEL: &str = "Checking PR watch reply destination";
const SUBCOMMAND: &str = " watch check-reply ";

const REASON: &str = "このチャットは pr-wake の送信用です。pr-wake は回答をこのチャットから直接読むので、送信元へは返信せず、回答はこのチャットに書いてください。";

// Where the hook goes: Codex's own hooks and the user's Claude Code settings, which a harnexus Claude chat reads.
pub(super) struct HookFiles<'path> {
    pub(super) codex: &'path Path,
    pub(super) claude: &'path Path,
}

pub(super) fn install(
    files: &HookFiles<'_>,
    program: &str,
    watch_state: &Path,
) -> Result<(), String> {
    let watch_state = watch_state
        .to_str()
        .ok_or("the watch state path is not UTF-8")?;
    let command = format!(
        "{}{SUBCOMMAND}{}",
        hooks::quote(program),
        hooks::quote(watch_state)
    );
    let is_ours = |entry: &Value| {
        entry["command"]
            .as_str()
            .is_some_and(|command| command.contains(SUBCOMMAND))
    };
    hooks::install(
        files.codex,
        &Handler {
            matcher: SEND_TO_THREAD,
            entry: json!({
                "type": "command",
                "command": command,
                "timeout": 5,
                "statusMessage": LABEL,
            }),
            is_ours: &is_ours,
        },
    )?;
    hooks::install(
        files.claude,
        &Handler {
            matcher: SEND_TO_THREAD,
            entry: json!({ "type": "command", "command": command, "timeout": 5 }),
            is_ours: &is_ours,
        },
    )
}

// Refuses a watched worker's message to the sender: the watch reads the answer in the worker's chat, so a reply would only start a turn there.
// `caller` is the chat the call came from, as `CODEX_THREAD_ID` names it.
pub(super) fn denial(
    event: &Value,
    caller: Option<&str>,
    watch_state: &Path,
) -> Result<Option<Value>, String> {
    let Some(target) = event["tool_input"]["threadId"].as_str() else {
        return Ok(None);
    };
    // A Claude chat's session differs from its chat, so the variable harnexus gives it decides first.
    let Some(caller) = caller.or_else(|| event["session_id"].as_str()) else {
        return Ok(None);
    };
    let sender = watch_record::load_sender(watch_state).map_err(|error| error.to_string())?;
    if sender.as_deref() != Some(target) {
        return Ok(None);
    }
    let links = watch_record::list_links(watch_state, &HashSet::new())
        .map_err(|error| error.to_string())?;
    Ok(links
        .iter()
        .any(|link| link.worker == caller)
        .then(|| hooks::denial(REASON)))
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::{
        app::watch::pr::{PrLink, PrRef},
        infra::record::{self, JsonLayout},
    };

    #[test]
    fn install_adds_the_hook_to_codex_and_claude_and_replaces_its_own_on_reinstall() {
        let home = tempfile::tempdir().expect("temporary home");
        let codex = home.path().join(".codex/hooks.json");
        let claude = home.path().join(".claude/settings.json");
        let other = json!({"matcher": SEND_TO_THREAD, "hooks": [{"type": "command", "command": "other hook"}]});
        record::save_json(
            &claude,
            &json!({"model": "opus", "hooks": {"PreToolUse": [other]}, "env": {"A": "1"}}),
            JsonLayout::TwoSpacesAndNewline,
        )
        .expect("write settings");
        let files = HookFiles {
            codex: &codex,
            claude: &claude,
        };

        let state = home.path().join("watcher's state");
        install(&files, "/old/pr-wake", &state).expect("install hook");
        install(&files, "/new/pr-wake", &state).expect("update hook");
        install(&files, "/new/pr-wake", &state).expect("reinstall hook");

        let command = format!(
            "'/new/pr-wake' watch check-reply '{}/watcher'\\''s state'",
            home.path().display()
        );
        let codex: Value = record::load_required_json(&codex).expect("read codex hooks");
        assert_eq!(
            codex,
            json!({"hooks": {"PreToolUse": [{"matcher": SEND_TO_THREAD, "hooks": [{
                "type": "command", "command": command, "timeout": 5, "statusMessage": LABEL,
            }]}]}})
        );
        let claude: Value = record::load_required_json(&claude).expect("read settings");
        let keys = claude
            .as_object()
            .expect("settings object")
            .keys()
            .collect::<Vec<_>>();
        assert_eq!(keys, ["model", "hooks", "env"]);
        assert_eq!(
            claude["hooks"]["PreToolUse"],
            json!([
                other,
                {"matcher": SEND_TO_THREAD, "hooks": [{"type": "command", "command": command, "timeout": 5}]},
            ])
        );
    }

    #[test]
    fn install_refuses_a_hooks_file_of_another_shape() {
        let home = tempfile::tempdir().expect("temporary home");
        let codex = home.path().join("hooks.json");
        let claude = home.path().join("settings.json");
        record::save_json(
            &claude,
            &json!({"hooks": []}),
            JsonLayout::TwoSpacesAndNewline,
        )
        .expect("write settings");

        let installed = install(
            &HookFiles {
                codex: &codex,
                claude: &claude,
            },
            "/pr-wake",
            home.path(),
        );

        assert!(
            installed
                .as_ref()
                .is_err_and(|error| error.contains("invalid hooks config")),
            "{installed:?}"
        );
    }

    #[test]
    fn only_a_watched_worker_messaging_the_sender_is_refused() {
        let state = tempfile::tempdir().expect("temporary state");
        let call = |target: &str| json!({"session_id": "claude-session", "tool_input": {"threadId": target}});
        watch_record::record_link(state.path(), &link("worker")).expect("record link");
        assert_eq!(
            denial(&call("sender"), Some("worker"), state.path()),
            Ok(None),
            "no sender is registered"
        );
        watch_record::record_sender(state.path(), "sender", "2026-11-26T00:00:00Z")
            .expect("record sender");

        let refused = denial(&call("sender"), Some("worker"), state.path())
            .expect("read the records")
            .expect("denial");
        assert_eq!(refused["hookSpecificOutput"]["permissionDecision"], "deny");
        for (name, target, caller) in [
            ("another_target", "orchestrator", Some("worker")),
            ("unwatched_chat", "sender", Some("someone")),
            ("session_is_not_the_chat", "sender", None),
        ] {
            assert_eq!(
                denial(&call(target), caller, state.path()),
                Ok(None),
                "case: {name}"
            );
        }
    }

    #[test]
    fn codex_chat_is_named_by_its_session_without_the_variable() {
        let state = tempfile::tempdir().expect("temporary state");
        watch_record::record_link(state.path(), &link("worker")).expect("record link");
        watch_record::record_sender(state.path(), "sender", "2026-11-26T00:00:00Z")
            .expect("record sender");
        let call = json!({"session_id": "worker", "tool_input": {"threadId": "sender"}});

        let refused = denial(&call, None, state.path()).expect("read the records");

        assert!(refused.is_some());
    }

    fn link(worker: &str) -> PrLink {
        PrLink {
            pr: PrRef {
                repo: "org/pay".to_owned(),
                number: 7,
            },
            url: "https://github.com/org/pay/pull/7".to_owned(),
            worker: worker.to_owned(),
            linked_at: Timestamp::UNIX_EPOCH,
        }
    }
}
