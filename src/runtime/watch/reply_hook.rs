use std::{collections::HashSet, path::Path};

use serde_json::{Value, json};

use crate::infra::{
    hooks::{self, Handler, SEND_TO_THREAD},
    watch_record,
};

const LABEL: &str = "Checking PR watch reply destination";
const SUBCOMMAND: &str = " watch check-reply ";

const REASON: &str = "送信先のチャットは pr-wake の送信用です。pr-wake は回答をあなたのチャットから直接読むので、送信元へは返信せず、回答は自分のチャットに書いてください。";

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
    // Ends well whatever the check does, so a broken or replaced program never refuses every chat's messages.
    let command = format!(
        "{}{SUBCOMMAND}{} || true",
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
    // Without Claude Code there is no file to put it in, and none is made.
    if !files.claude.parent().is_some_and(Path::is_dir) {
        return Ok(());
    }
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
    for link in links.iter().filter(|link| link.worker == caller) {
        let state = watch_record::load_watch_state(watch_state, &link.pr)
            .map_err(|error| error.to_string())?;
        // Only while a message from the watch to this chat waits for its answer.
        let awaiting = state.delivered.is_some() || state.halted.is_some();
        if state.worker.as_deref() == Some(caller) && awaiting && !state.status.is_over() {
            return Ok(Some(hooks::denial(REASON)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use rstest::rstest;
    use serde_json::Map;

    use super::*;
    use crate::{
        app::watch::{
            pr::{PrLink, PrRef},
            state::{Delivered, WatchState, WatchStatus},
        },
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
            "'/new/pr-wake' watch check-reply '{}/watcher'\\''s state' || true",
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
    fn claude_settings_are_left_alone_without_claude_code() {
        let home = tempfile::tempdir().expect("temporary home");
        let codex = home.path().join(".codex/hooks.json");
        let claude = home.path().join(".claude/settings.json");

        install(
            &HookFiles {
                codex: &codex,
                claude: &claude,
            },
            "/pr-wake",
            home.path(),
        )
        .expect("install hook");

        assert!(codex.exists());
        assert!(!home.path().join(".claude").exists());
    }

    #[test]
    fn worker_answering_a_watch_message_is_refused_only_toward_the_sender() {
        let state = tempfile::tempdir().expect("temporary state");
        let call = |target: &str| json!({"session_id": "claude-session", "tool_input": {"threadId": target}});
        watch(state.path(), "worker", |state| {
            state.delivered = Some(delivered());
        });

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

    #[rstest]
    #[case::answered(|_: &mut WatchState| {}, false)]
    #[case::halted(|state: &mut WatchState| state.halted = Some(Map::new()), true)]
    #[case::ended(|state: &mut WatchState| {
        state.delivered = Some(delivered());
        state.status = WatchStatus::Ended;
    }, false)]
    #[case::handed_over(|state: &mut WatchState| {
        state.delivered = Some(delivered());
        state.worker = Some("earlier".to_owned());
    }, false)]
    fn only_a_message_still_awaiting_its_answer_is_guarded(
        #[case] change: fn(&mut WatchState),
        #[case] refused: bool,
    ) {
        let state = tempfile::tempdir().expect("temporary state");
        watch_record::record_sender(state.path(), "sender", "2026-11-26T00:00:00Z")
            .expect("record sender");
        watch(state.path(), "worker", change);
        let call = json!({"tool_input": {"threadId": "sender"}});

        let denied = denial(&call, Some("worker"), state.path()).expect("read the records");

        assert_eq!(denied.is_some(), refused);
    }

    #[test]
    fn codex_chat_is_named_by_its_session_without_the_variable() {
        let state = tempfile::tempdir().expect("temporary state");
        watch(state.path(), "worker", |state| {
            state.delivered = Some(delivered());
        });
        watch_record::record_sender(state.path(), "sender", "2026-11-26T00:00:00Z")
            .expect("record sender");
        let call = json!({"session_id": "worker", "tool_input": {"threadId": "sender"}});

        let refused = denial(&call, None, state.path()).expect("read the records");

        assert!(refused.is_some());
    }

    // Links the worker and saves the PR's state as the watch would after `change`.
    fn watch(root: &Path, worker: &str, change: impl FnOnce(&mut WatchState)) {
        let link = link(worker);
        watch_record::record_link(root, &link).expect("record link");
        let mut state = WatchState {
            worker: Some(worker.to_owned()),
            ..WatchState::default()
        };
        change(&mut state);
        watch_record::save_watch_state(root, &link.pr, &state).expect("save state");
    }

    fn delivered() -> Delivered {
        Delivered {
            at: Timestamp::UNIX_EPOCH,
            sender: "sender".to_owned(),
            prompt: "PR".to_owned(),
            findings: Vec::new(),
            follow_up: false,
            events: Vec::new(),
            lost: false,
        }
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
