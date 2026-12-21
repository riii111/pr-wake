use std::{path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

use super::{
    Failure,
    log::{Entry, Log},
};
use crate::{
    app::watch::{
        config::WatchConfig,
        pr::{self, GitHub, PrRef},
    },
    infra::{
        command::ExternalCommand,
        record::{self, JsonLayout},
        stop::StopRequest,
        watch_record,
    },
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Subscription {
    pr: String,
    thread_id: String,
    generation: String,
    event_id: String,
    state: DeliveryState,
    #[serde(default = "enabled")]
    enabled: bool,
}

const fn enabled() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeliveryState {
    Waiting,
    Sending,
    Sent,
    Rejected,
}

fn lock(root: &Path) -> Result<record::ProcessLock, Failure> {
    record::hold_lock(&root.join("merge-notices.lock"))
        .map_err(Failure::State)?
        .ok_or_else(|| {
            Failure::Refused("merge notification records are busy; try again".to_owned())
        })
}

fn load(root: &Path) -> Result<Vec<Subscription>, Failure> {
    record::load_json(&root.join("merge-notices.json"))
        .map(Option::unwrap_or_default)
        .map_err(Failure::State)
}

fn save(root: &Path, subscriptions: &[Subscription]) -> Result<(), Failure> {
    record::save_json(
        &root.join("merge-notices.json"),
        &subscriptions,
        JsonLayout::OneSpace,
    )
    .map_err(Failure::State)
}

pub(super) fn register(
    root: &Path,
    url: &str,
    thread: &str,
    generation: &str,
) -> Result<String, Failure> {
    let named = pr::github_pr(url)
        .ok_or_else(|| Failure::Refused("a GitHub PR URL is required".to_owned()))?;
    if generation.trim() != generation
        || generation.is_empty()
        || generation.len() > 256
        || generation
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Failure::Refused(
            "a generation without whitespace is required".to_owned(),
        ));
    }
    let _lock = lock(root)?;
    let linked = watch_record::load_link(root, &named.pr)
        .map_err(Failure::State)?
        .filter(|linked| linked.pr.is_same(&named.pr))
        .ok_or_else(|| Failure::Refused("the PR must already be linked to a worker".to_owned()))?;
    let mut subscriptions = load(root)?;
    if let Some(entry) = subscriptions
        .iter_mut()
        .find(|entry| same(entry, &named.pr, thread, generation))
    {
        entry.enabled = true;
    } else {
        let identity = json!([
            named.pr.repo.to_lowercase(),
            named.pr.number,
            thread,
            generation
        ]);
        let digest = Sha256::digest(identity.to_string().as_bytes());
        let event_id = digest
            .iter()
            .fold(String::from("pr-wake-"), |mut id, byte| {
                let _ = write!(id, "{byte:02x}");
                id
            });
        subscriptions.push(Subscription {
            pr: linked.url,
            thread_id: thread.to_owned(),
            generation: generation.to_owned(),
            event_id,
            state: DeliveryState::Waiting,
            enabled: true,
        });
    }
    save(root, &subscriptions)?;
    Ok(json!({"watched": named.url, "threadId": thread, "generation": generation}).to_string())
}

pub(super) fn unregister(
    root: &Path,
    url: &str,
    thread: &str,
    generation: &str,
) -> Result<String, Failure> {
    let named = pr::github_pr(url)
        .ok_or_else(|| Failure::Refused("a GitHub PR URL is required".to_owned()))?;
    let _lock = lock(root)?;
    let mut subscriptions = load(root)?;
    for entry in &mut subscriptions {
        if same(entry, &named.pr, thread, generation) {
            entry.enabled = false;
        }
    }
    save(root, &subscriptions)?;
    Ok(json!({"unwatched": named.url, "threadId": thread, "generation": generation}).to_string())
}

pub(super) fn status(root: &Path, thread: &str) -> Result<String, Failure> {
    let _lock = lock(root)?;
    let subscriptions = load(root)?;
    Ok(json!({"subscriptions": subscriptions.iter().filter(|entry| entry.enabled && entry.thread_id == thread).collect::<Vec<_>>()}).to_string())
}

fn same(entry: &Subscription, pr: &PrRef, thread: &str, generation: &str) -> bool {
    entry.thread_id == thread
        && entry.generation == generation
        && pr::github_pr(&entry.pr).is_some_and(|named| named.pr.is_same(pr))
}

pub(super) fn poll(
    root: &Path,
    config: &WatchConfig,
    github: &mut dyn GitHub,
    log: &dyn Log,
    send: &dyn Fn(&Value) -> Option<String>,
) -> Result<(), Failure> {
    let _lock = lock(root)?;
    let mut subscriptions = load(root)?;
    for index in 0..subscriptions.len() {
        let entry = &subscriptions[index];
        if !entry.enabled || entry.state != DeliveryState::Waiting {
            continue;
        }
        let Some(named) = pr::github_pr(&entry.pr) else {
            continue;
        };
        let Some(account) = config.account_for(&named.pr.repo) else {
            continue;
        };
        let Ok(summaries) = github.summaries(account, &[named.pr], &config.review_bots) else {
            continue;
        };
        if summaries
            .first()
            .and_then(Option::as_ref)
            .is_none_or(|summary| summary.state != "MERGED")
        {
            continue;
        }
        let input = json!({"threadId": entry.thread_id, "generation": entry.generation, "eventId": entry.event_id,
            "prompt": format!("{} がマージ済みと観測された。GitHub の状態を再照合し、許可された後続作業を判断してください。", entry.pr)});
        subscriptions[index].state = DeliveryState::Sending;
        save(root, &subscriptions)?;
        let outcome = send(&input);
        subscriptions[index].state = match outcome.as_deref() {
            Some("done") => DeliveryState::Sent,
            Some("not_sent") => DeliveryState::Waiting,
            Some("rejected" | "invalid") => DeliveryState::Rejected,
            _ => DeliveryState::Sending,
        };
        save(root, &subscriptions)?;
        log.write(
            Entry::new("merge_notice")
                .with("pr", subscriptions[index].pr.as_str())
                .with("outcome", outcome.as_deref().unwrap_or("unknown")),
        );
    }
    Ok(())
}

pub(super) fn send(input: &Value, stop: &StopRequest) -> Option<String> {
    let local = std::env::home_dir().map(|home| home.join(".local/bin/harnexus"));
    let program = local
        .filter(|path| path.is_file())
        .map_or_else(|| "harnexus".into(), std::path::PathBuf::into_os_string);
    let result = ExternalCommand::new(program, Duration::from_secs(30))
        .arguments(["observer", "event", "pr-wake"])
        .input(input.to_string())
        .run(stop);
    let output = match result {
        Ok(output) => output,
        Err(error) if !error.started() => return Some("not_sent".to_owned()),
        Err(_) => return None,
    };
    serde_json::from_slice::<Value>(&output.stdout)
        .ok()?
        .get("outcome")?
        .as_str()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::watch::{
        pr::{PrDetail, PrLink, ReadError},
        reviewers::ReviewBot,
        state::PrSummary,
    };
    use std::{cell::RefCell, collections::BTreeMap, fs};

    const PR: &str = "https://github.com/org/pay/pull/7";

    struct FakeGithub {
        state: &'static str,
    }
    impl GitHub for FakeGithub {
        fn summaries(
            &mut self,
            _: &str,
            prs: &[PrRef],
            _: &[ReviewBot],
        ) -> Result<Vec<Option<PrSummary>>, ReadError> {
            Ok(prs
                .iter()
                .map(|_| {
                    Some(PrSummary {
                        state: self.state.to_owned(),
                        is_draft: false,
                        head: "head".to_owned(),
                        updated_at: "2026-01-01T00:00:00Z".to_owned(),
                        mergeable: "MERGEABLE".to_owned(),
                        bots: BTreeMap::new(),
                        rollup: None,
                    })
                })
                .collect())
        }
        fn detail(&mut self, _: &str, _: &PrRef, _: &[ReviewBot]) -> Result<PrDetail, ReadError> {
            unreachable!()
        }
        fn open_pulls(&mut self, _: &str, _: &str) -> Result<Vec<PrRef>, ReadError> {
            unreachable!()
        }
    }
    struct Quiet;
    impl Log for Quiet {
        fn write(&self, _: Entry) {}
    }

    fn setup() -> (tempfile::TempDir, WatchConfig) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let named = pr::github_pr(PR).expect("PR URL");
        watch_record::record_link(
            dir.path(),
            &PrLink {
                pr: named.pr,
                url: named.url,
                worker: "worker".to_owned(),
                linked_at: "2026-01-01T00:00:00Z".parse().expect("timestamp"),
            },
        )
        .expect("link");
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"repositories":{"org/pay":{"account":"owner"}}}"#).expect("config");
        let config = watch_record::load_config(&path).expect("read config");
        (dir, config)
    }

    #[test]
    fn closed_is_not_merged_and_a_definite_failure_retries_without_duplicate_delivery() {
        let (dir, config) = setup();
        register(dir.path(), PR, "parent", "generation").expect("register");
        register(dir.path(), PR, "parent", "generation").expect("register twice");
        let messages = RefCell::new(Vec::new());
        let send = |input: &Value| {
            messages.borrow_mut().push(input.clone());
            Some("not_sent".to_owned())
        };
        poll(
            dir.path(),
            &config,
            &mut FakeGithub { state: "CLOSED" },
            &Quiet,
            &send,
        )
        .expect("poll closed");
        assert!(messages.borrow().is_empty());
        poll(
            dir.path(),
            &config,
            &mut FakeGithub { state: "MERGED" },
            &Quiet,
            &send,
        )
        .expect("poll merged");
        let accept = |input: &Value| {
            messages.borrow_mut().push(input.clone());
            Some("done".to_owned())
        };
        poll(
            dir.path(),
            &config,
            &mut FakeGithub { state: "MERGED" },
            &Quiet,
            &accept,
        )
        .expect("retry");
        poll(
            dir.path(),
            &config,
            &mut FakeGithub { state: "MERGED" },
            &Quiet,
            &accept,
        )
        .expect("poll again");
        let messages = messages.borrow();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], messages[1]);
        assert_eq!(messages[0]["threadId"], "parent");
        assert_eq!(messages[0]["generation"], "generation");
        assert_eq!(
            watch_record::load_link(dir.path(), &pr::github_pr(PR).expect("PR").pr)
                .expect("link")
                .expect("linked")
                .worker,
            "worker"
        );
    }

    #[test]
    fn unknown_delivery_is_not_retried_and_unregistration_is_scoped_to_the_caller() {
        let (dir, config) = setup();
        register(dir.path(), PR, "parent-a", "generation-a").expect("register A");
        register(dir.path(), PR, "parent-b", "generation-b").expect("register B");
        unregister(dir.path(), PR, "parent-a", "generation-a").expect("unregister A");
        let messages = RefCell::new(Vec::new());
        let send = |input: &Value| {
            messages.borrow_mut().push(input.clone());
            None
        };
        poll(
            dir.path(),
            &config,
            &mut FakeGithub { state: "MERGED" },
            &Quiet,
            &send,
        )
        .expect("poll");
        unregister(dir.path(), PR, "parent-b", "generation-b").expect("unregister B");
        register(dir.path(), PR, "parent-b", "generation-b").expect("reregister B");
        poll(
            dir.path(),
            &config,
            &mut FakeGithub { state: "MERGED" },
            &Quiet,
            &send,
        )
        .expect("poll after restart and reregistration");
        assert_eq!(messages.borrow().len(), 1);
        assert_eq!(messages.borrow()[0]["threadId"], "parent-b");
        assert!(
            status(dir.path(), "parent-a")
                .expect("status")
                .contains("[]")
        );
        assert!(
            status(dir.path(), "parent-b")
                .expect("status")
                .contains("sending")
        );
    }

    #[test]
    fn refuses_a_pr_without_a_worker_link() {
        let dir = tempfile::tempdir().expect("temporary directory");
        assert!(register(dir.path(), PR, "parent", "generation").is_err());
    }
}
