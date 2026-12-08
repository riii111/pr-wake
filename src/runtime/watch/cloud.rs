use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    log::{Entry, Log, StdoutLog},
    pause,
};
use crate::{
    app::watch::{
        config::WatchConfig,
        pr::{self, PrLink},
        worker::CLOUD_WORKER,
    },
    infra::{
        command::{ToolCall, run_tool},
        harnexus::{Bridge, CallTimeouts, result_text},
        record::{self, BaseDirectories, JsonLayout},
        stop::StopRequest,
        watch_record::{self, WatchPaths},
    },
};

const INTERVAL: Duration = Duration::from_secs(60);

pub(super) fn run(paths: &WatchPaths, socket: Result<PathBuf, String>, stop: &StopRequest) {
    let Some(registry) = registry_path() else {
        return;
    };
    let bridge = Bridge::new(
        socket,
        CallTimeouts {
            query: Duration::from_secs(5),
            call: Duration::from_secs(30),
        },
        stop.clone(),
    );
    while !stop.is_requested() {
        if let Err(error) = poll(paths, &registry, &bridge, stop) {
            StdoutLog.write(Entry::new("cloud_scan_failed").with("reason", error));
        }
        pause(stop, INTERVAL);
    }
}

fn registry_path() -> Option<PathBuf> {
    Some(
        BaseDirectories::from_environment()?
            .state_home()
            .join("task-orchestration/codex-cloud-workers.sqlite3"),
    )
}

pub(super) fn allows(worker: &str, stop: &StopRequest) -> bool {
    registry_path()
        .and_then(|path| registered(&path, stop).ok())
        .is_some_and(|workers| workers.iter().any(|id| id == worker))
}

fn registered(registry: &Path, stop: &StopRequest) -> Result<Vec<String>, &'static str> {
    if !registry.try_exists().map_err(|_| "registry unreadable")? {
        return Ok(Vec::new());
    }
    let bytes = run_tool(&ToolCall {
        program: Path::new("/usr/bin/sqlite3"),
        arguments: vec![
            "-batch".into(),
            "-readonly".into(),
            registry.into(),
            "SELECT thread_id FROM workers WHERE thread_id IS NOT NULL".into(),
        ],
        timeout: Duration::from_secs(5),
        stop,
    })
    .map_err(|_| "registry read failed")?;
    let rows = std::str::from_utf8(&bytes).map_err(|_| "invalid worker registry")?;
    rows.lines()
        .map(|id| {
            if id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
            {
                Ok(id.to_owned())
            } else {
                Err("invalid registered worker id")
            }
        })
        .collect()
}

fn poll(
    paths: &WatchPaths,
    registry: &Path,
    bridge: &Bridge,
    stop: &StopRequest,
) -> Result<(), &'static str> {
    let workers = registered(registry, stop)?;
    if workers.is_empty() {
        return Ok(());
    }
    let sender = watch_record::load_sender(&paths.state)
        .map_err(|_| "sender unreadable")?
        .ok_or("no sender registered")?;
    let config = watch_record::load_config(&paths.config).map_err(|_| "config unreadable")?;
    for worker in workers {
        if stop.is_requested() {
            break;
        }
        let read = |args: &Map<String, Value>| {
            if stop.is_requested() || !registered(registry, stop)?.contains(&worker) {
                return Err("worker no longer registered");
            }
            let answer = bridge.call(&sender, "read_thread", args);
            if answer.get("outcome").and_then(Value::as_str) != Some("done") {
                return Err("read_thread failed");
            }
            serde_json::from_str(&result_text(&answer)).map_err(|_| "invalid thread response")
        };
        if let Err(reason) = scan(&paths.state, &worker, &config, read) {
            StdoutLog.write(
                Entry::new("cloud_worker_scan_failed")
                    .with("worker", worker)
                    .with("reason", reason),
            );
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Turn {
    id: String,
    status: String,
    started_at: Option<f64>,
    items: Vec<Value>,
    next_item_cursor: Option<String>,
}

fn scan(
    root: &Path,
    worker: &str,
    config: &WatchConfig,
    mut read: impl FnMut(&Map<String, Value>) -> Result<Value, &'static str>,
) -> Result<(), &'static str> {
    let checkpoint = root.join(format!("cloud-{worker}.json"));
    let previous: Option<String> =
        record::load_json(&checkpoint).map_err(|_| "checkpoint unreadable")?;
    let mut newest = None;
    let mut args = Map::from_iter([
        ("threadId".into(), json!(worker)),
        ("hostId".into(), json!("durable")),
        ("turnLimit".into(), json!(1)),
        ("itemLimit".into(), json!(32)),
        ("includeOutputs".into(), json!(true)),
        ("maxOutputCharsPerItem".into(), json!(20000)),
    ]);
    let mut cursors = HashSet::new();
    loop {
        let page = read(&args)?;
        if page["thread"]["id"] != worker || page["thread"]["hostId"] != "durable" {
            return Err("unexpected thread");
        }
        let turns: Vec<Turn> =
            serde_json::from_value(page["turns"].clone()).map_err(|_| "invalid turns")?;
        for turn in turns {
            if previous.as_ref() == Some(&turn.id) {
                return save_checkpoint(&checkpoint, newest);
            }
            if newest.is_none() && turn.status == "completed" {
                newest = Some(turn.id.clone());
            }
            let mut items = turn.items;
            let mut next = turn.next_item_cursor;
            loop {
                for item in &items {
                    if let Some(pr) = created_pr(item)
                        && config.account_for(&pr.pr.repo).is_some()
                    {
                        let at = jiff::SignedDuration::try_from_secs_f64(
                            turn.started_at.ok_or("missing creation turn time")?,
                        )
                        .and_then(Timestamp::from_duration)
                        .map_err(|_| "invalid creation turn time")?;
                        let link = PrLink {
                            pr: pr.pr,
                            url: pr.url,
                            worker: format!("{CLOUD_WORKER}{worker}"),
                            linked_at: at,
                        };
                        if watch_record::discover_link(root, &link)
                            .map_err(|_| "link write failed")?
                        {
                            StdoutLog.write(
                                Entry::new("cloud_pr_linked")
                                    .with("pr", link.url)
                                    .with("worker", worker),
                            );
                        }
                    }
                }
                let Some(cursor) = next else {
                    break;
                };
                if !cursors.insert(cursor.clone()) {
                    return Err("repeated item cursor");
                }
                let mut item_args = args.clone();
                item_args.remove("cursor");
                item_args.insert("itemCursor".into(), cursor.into());
                let more = read(&item_args)?;
                if more["threadId"] != worker || more["turnId"] != turn.id {
                    return Err("unexpected item page");
                }
                items.clone_from(more["items"].as_array().ok_or("invalid items")?);
                next = more["nextItemCursor"].as_str().map(str::to_owned);
            }
        }
        match page["page"]["hasMore"].as_bool() {
            Some(false) => break,
            Some(true) => {
                let cursor = page["page"]["nextCursor"]
                    .as_str()
                    .ok_or("missing next cursor")?;
                if !cursors.insert(cursor.to_owned()) {
                    return Err("repeated turn cursor");
                }
                args.insert("cursor".into(), cursor.into());
            }
            None => return Err("invalid thread page"),
        }
    }
    save_checkpoint(&checkpoint, newest)
}

fn save_checkpoint(path: &Path, newest: Option<String>) -> Result<(), &'static str> {
    if let Some(turn) = newest {
        record::save_json(path, &turn, JsonLayout::OneSpace)
            .map_err(|_| "checkpoint write failed")?;
    }
    Ok(())
}

fn created_pr(item: &Value) -> Option<pr::GithubPr> {
    if item["type"] != "commandExecution"
        || item["status"] != "completed"
        || item["exitCode"].as_i64() != Some(0)
        || item["commandTruncated"] == true
        || item["output"]["truncated"] == true
    {
        return None;
    }
    let displayed = item["command"].as_str()?;
    let argv = shell_words::split(displayed).ok()?;
    let command = match argv.as_slice() {
        [shell, flag, script]
            if matches!(
                Path::new(shell).file_name()?.to_str()?,
                "sh" | "bash" | "zsh"
            ) && matches!(flag.as_str(), "-lc" | "-c") =>
        {
            script
        }
        _ => displayed,
    };
    if !direct_create(command) {
        return None;
    }
    let mut url = None;
    let output = match item.get("output") {
        Some(output) => output.get("text")?.as_str()?,
        None => item.get("aggregatedOutput")?.as_str()?,
    };
    for line in output.trim().lines() {
        if line.is_empty()
            || line.starts_with("hint:")
            || line.starts_with("    gh event listen ")
            || line.starts_with("  - ")
        {
            continue;
        }
        let pr = pr::github_pr(line)?;
        if pr.url != line || url.is_some() {
            return None;
        }
        url = Some(pr);
    }
    url
}

fn direct_create(command: &str) -> bool {
    let Ok(args) = shell_words::split(command) else {
        return false;
    };
    if !matches!(args.as_slice(), [gh,pr,create,..] if gh == "gh" && pr == "pr" && create == "create")
        || args
            .iter()
            .any(|s| matches!(s.as_str(), "--dry-run" | "--web" | "-w"))
    {
        return false;
    }
    let mut quote = None;
    let mut chars = command.trim().chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None | Some('"'), '\\') => {
                chars.next();
            }
            (None, '\'' | '"') => quote = Some(ch),
            (Some(open), close) if open == close => quote = None,
            (None, '&' | '|' | ';' | '\n' | '<' | '>') => return false,
            _ => {}
        }
    }
    quote.is_none()
}

#[cfg(test)]
mod tests;
