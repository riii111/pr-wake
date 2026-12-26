use super::*;
use std::process::Command;
use tempfile::tempdir;

const WORKER: &str = "96729258-0d86-4771-9f59-6ee4d981edc5";
const URL: &str = "https://github.com/demo/repo/pull/3";

fn command(cmd: &str) -> Value {
    json!({"type":"commandExecution","status":"completed","exitCode":0,"command":cmd,
           "output":{"text":format!("hint: an event is available\n{URL}\n"),"truncated":false}})
}

#[test]
fn registry_excludes_pending_reservations_and_never_creates_a_database() {
    let directory = tempdir().expect("tempdir");
    let registry = directory.path().join("workers.sqlite3");
    let stop = StopRequest::default();

    assert_eq!(registered(&registry, &stop), Ok(vec![]));
    assert!(!registry.exists());

    let sql = format!(
        "CREATE TABLE workers(thread_id TEXT); INSERT INTO workers VALUES(NULL),('{WORKER}');"
    );

    assert!(
        Command::new("/usr/bin/sqlite3")
            .arg(&registry)
            .arg(sql)
            .status()
            .expect("create fixture")
            .success()
    );
    assert_eq!(registered(&registry, &stop), Ok(vec![WORKER.to_owned()]));
}

#[test]
fn only_a_successful_direct_create_counts() {
    let direct = command("/bin/bash -lc 'gh pr create --draft --title \"one; two\"'");

    assert_eq!(created_pr(&direct).expect("created PR").url, URL);

    let mut protocol_item = direct.clone();
    protocol_item
        .as_object_mut()
        .expect("item")
        .remove("output");
    protocol_item["aggregatedOutput"] = json!(URL);

    assert_eq!(
        created_pr(&protocol_item).expect("protocol output").url,
        URL
    );

    for (key, value) in [
        ("type", json!("agentMessage")),
        ("exitCode", json!(1)),
        ("commandTruncated", json!(true)),
        ("output", json!({"text": URL, "truncated": true})),
        ("command", json!("gh pr create; echo fake")),
        ("command", json!("gh pr view")),
        ("command", json!("gh pr create --dry-run")),
    ] {
        let mut other = direct.clone();
        other[key] = value;

        assert!(created_pr(&other).is_none());
    }
}

#[test]
fn interrupted_scan_replays_without_overwriting_a_handoff() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path();
    let cfg = serde_json::from_value(json!({"repositories":{"demo/repo":{"account":"owner"}}}))
        .expect("config");

    let page = json!({"thread":{"id":WORKER,"hostId":"durable"},"page":{"hasMore":true,"nextCursor":"prev"},
      "turns":[{"id":"t1","status":"completed","startedAt":1_451_606_400.5,"items":[],"nextItemCursor":"items"}]});
    let mut outside = command("gh pr create");
    let other = "https://github.com/demo/other/pull/4";
    outside["output"]["text"] = json!(other);
    let item = json!({"threadId":WORKER,"turnId":"t1","items":[command("gh pr create"), outside],"nextItemCursor":null});
    let end =
        json!({"thread":{"id":WORKER,"hostId":"durable"},"page":{"hasMore":false},"turns":[]});

    let read = |args: &Map<String, Value>| {
        assert_eq!(args["threadId"], WORKER);
        assert_eq!(args["hostId"], "durable");
        if args.contains_key("itemCursor") {
            Ok(item.clone())
        } else if args.contains_key("cursor") {
            Err("offline")
        } else {
            Ok(page.clone())
        }
    };

    let interrupted = scan(root, WORKER, &cfg, read);
    let other = pr::github_pr(other).expect("PR").pr;
    let key = pr::github_pr(URL).expect("PR").pr;
    let mut link = watch_record::load_link(root, &key)
        .expect("read")
        .expect("linked PR");
    let checkpoint = root.join(format!("cloud-{WORKER}.json"));

    assert_eq!(interrupted, Err("offline"));
    assert_eq!(watch_record::load_link(root, &other).expect("read"), None);
    assert_eq!(link.worker, format!("cloud:{WORKER}"));
    assert_eq!(link.linked_at.as_second(), 1_451_606_400);
    assert!(!checkpoint.exists());

    link.worker = "new-owner".to_owned();
    watch_record::record_link(root, &link).expect("handoff");

    scan(root, WORKER, &cfg, |args| {
        if args.contains_key("cursor") {
            Ok(end.clone())
        } else {
            read(args)
        }
    })
    .expect("resume");

    assert_eq!(
        watch_record::load_link(root, &key).expect("read"),
        Some(link)
    );

    let mut reads = 0;

    scan(root, WORKER, &cfg, |_| {
        reads += 1;
        Ok(page.clone())
    })
    .expect("restart");

    assert_eq!(reads, 1);
}
