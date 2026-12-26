use std::{
    collections::BTreeMap, ffi::OsString, iter, path::Path, sync::atomic::AtomicUsize,
    time::Instant,
};

use jiff::{SignedDuration, civil::Time};
use serde::Deserialize as _;
use serde_json::json;

use super::*;
use crate::{
    app::review::{
        config::{Batches, ConfigFile, ReviewConfig},
        selection::queue,
        with_request, with_worktree,
    },
    infra::{
        codex_app::new_chat_link,
        command::{RunTool, ToolCall},
        review_record::ReviewChat,
    },
    runtime::review::{Commands, CreateChat, Delivery, SendToChat, pause},
};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const CODE_REVIEW: &str =
    r#"{"activationType":"actionClicked","activationValue":"コードレビュー"}"#;

type Answer = Arc<dyn Fn(&ToolCall<'_>) -> Result<Vec<u8>, String> + Send + Sync>;
type Alerter<'alerter> = &'alerter (dyn Fn(&ToolCall<'_>) -> Result<Vec<u8>, String> + Sync);

// GitHub, git, alerter and the App as the daemon sees them through its tools.
struct Fixture {
    home: tempfile::TempDir,
    paths: ReviewPaths,
    config: ReviewConfig,
    // "owner/repo#number" to the JSON of its review_requested events.
    events: Mutex<BTreeMap<String, String>>,
    answer: Mutex<String>,
    // Taken before the default answers, the latest first.
    overrides: Mutex<Vec<(String, Answer)>>,
    calls: Mutex<Vec<String>>,
    logs: Mutex<Vec<String>>,
    opened: Mutex<Vec<String>>,
    head: Mutex<String>,
    delivery: Mutex<Delivery>,
    // Each prompt sent to a linked chat, after the chat.
    sent: Mutex<Vec<(String, String)>>,
    creation: Mutex<Created>,
    // Run as a chat is created.
    on_create: Mutex<Option<Box<dyn Fn() + Send>>>,
    // Each prompt a new chat was started with, after its title.
    started: Mutex<Vec<(String, String)>>,
    inbox: Mutex<String>,
    // Whether every PR is open and whom it asks to review, as GitHub answers now.
    live: Mutex<serde_json::Value>,
    // The same for one PR number, in place of `live`.
    live_of: Mutex<BTreeMap<String, serde_json::Value>>,
}

#[derive(Default)]
struct Setup<'setup> {
    // Answered by the test itself, which may wait for the notification to close.
    alerter: Option<Alerter<'setup>>,
    pause: Pause<'setup>,
    now: Option<&'setup (dyn Fn() -> Timestamp + Sync)>,
}

#[derive(Default)]
enum Pause<'pause> {
    #[default]
    Immediate,
    // As the agent waits, so a stop ends the poll loop.
    Real,
    With(&'pause (dyn Fn(Duration) -> bool + Sync)),
}

#[test]
fn origin_credentials_do_not_reach_failure_outputs() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(12, 30)]);
    fixture.request("acme/app", 12, &[requested(30, "sato")]);
    fixture.answer_with("git -C ", |_| {
        Ok(b"https://demo:FAKE_MARKER@github.com/acme/app.git".to_vec())
    });
    let now = || tokyo("2026-11-18T10:51:00");

    fixture.with_daemon(
        &Setup {
            now: Some(&now),
            ..Setup::default()
        },
        |daemon, _| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("poll before the batch");
            daemon.batch_once();
        },
    );

    let state = fixture.state();
    let request = &state.requests["acme/app#12@30"];

    assert_eq!(request.status, Status::Failed);

    let error = request.error.as_deref().expect("failure error");
    assert!(error.contains("acme/app"));
    assert!(error.contains(&fixture.home.path().join("src/app").display().to_string()));
    assert!(!error.contains("FAKE_MARKER"));

    let saved = std::fs::read_to_string(fixture.paths.state_file()).expect("read state file");
    assert!(!saved.contains("FAKE_MARKER"));

    let logs = fixture.logs.lock().expect("read logs");
    assert!(logs.iter().any(|line| line.contains("launch failed")));
    assert!(logs.iter().all(|line| !line.contains("FAKE_MARKER")));
    drop(logs);

    let notices = fixture.calls_starting("osascript ");
    assert_ne!(notices, [] as [String; 0]);
    assert!(notices.iter().all(|line| !line.contains("FAKE_MARKER")));
}

#[test]
fn each_request_is_notified_once_and_the_choice_opened() {
    let fixture = Fixture::new();
    fixture.answer(CODE_REVIEW);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);

    fixture.with_daemon(&Setup::default(), |daemon, stop| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("poll");
        assert_eq!(
            daemon.queued_count(),
            0,
            "the first poll is only a baseline"
        );

        notifying(daemon, stop, || {
            fixture.request("acme/app", 12, &[requested(30, "sato")]);
            daemon.poll_once(&mut cache).expect("poll");
            fixture.wait_status("acme/app#12@30", Status::Launched);
        });
    });

    let worktree = fixture.worktree_at(HEAD);

    assert_eq!(
        fixture.started(),
        [fixture.review_chat_at(HEAD, "acme/app#12@30")],
        "a chat is tried first"
    );
    assert_eq!(
        fixture.opened(),
        [fixture.new_chat_at(HEAD, "acme/app#12@30")]
    );
    assert_eq!(fixture.sent(), []);
    let launched = fixture.state().requests["acme/app#12@30"].clone();
    assert_eq!(launched.choice.as_deref(), Some("code"));
    assert_eq!(launched.head_sha.as_deref(), Some(HEAD));
    assert_eq!(launched.worktree, Some(worktree.display().to_string()));
    assert!(
        !launched.review_started,
        "a draft in a composer has not started"
    );
}

#[test]
fn started_chat_runs_the_review_at_the_head_and_takes_the_prs_re_requests() {
    const LATER: &str = "fedcba9876543210fedcba9876543210fedcba98";
    let fixture = Fixture::new();
    fixture.answer(CODE_REVIEW);
    fixture.set_creation(Created::Started("new-chat".to_owned()));
    let first = [requested(30, "sato")];
    let second = [requested(30, "sato"), requested(31, "sato")];
    let third = [
        requested(30, "sato"),
        requested(31, "sato"),
        requested(32, "sato"),
    ];

    fixture.with_daemon(&Setup::default(), |daemon, stop| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("baseline poll");
        notifying(daemon, stop, || {
            fixture.request("acme/app", 12, &first);
            daemon.poll_once(&mut cache).expect("poll the request");
            fixture.wait_status("acme/app#12@30", Status::Launched);

            fixture.set_head(LATER);
            fixture.request("acme/app", 12, &second);
            daemon.poll_once(&mut cache).expect("poll the re-request");
            fixture.wait_status("acme/app#12@31", Status::Launched);

            fixture.request("acme/app", 12, &third);
            daemon
                .poll_once(&mut cache)
                .expect("poll the re-request of the same head");
            fixture.wait_status("acme/app#12@32", Status::Launched);
        });
    });

    assert_eq!(
        fixture.started(),
        [fixture.review_chat_at(HEAD, "acme/app#12@30")]
    );
    assert_eq!(fixture.opened(), Vec::<String>::new());
    assert!(fixture.state().requests["acme/app#12@30"].review_started);
    let to_chat = |key| {
        (
            "new-chat".to_owned(),
            fixture.worktree_prompt_at(LATER, key),
        )
    };
    assert_eq!(
        fixture.sent(),
        [to_chat("acme/app#12@31"), to_chat("acme/app#12@32")],
        "each re-request of one head is told apart by its key"
    );
    assert_eq!(
        fixture.count_calls("alerter "),
        1,
        "only the first request is asked"
    );
    assert_eq!(
        fixture.count_calls("再レビューを紐づけ済みのチャットへ送りました"),
        2
    );
}

#[test]
fn chat_that_may_have_started_is_reported_without_opening_another() {
    let fixture = Fixture::new();
    fixture.answer(CODE_REVIEW);
    fixture.set_creation(Created::Unknown("unknown: no answer".to_owned()));

    fixture.with_daemon(&Setup::default(), |daemon, stop| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("baseline poll");
        notifying(daemon, stop, || {
            fixture.request("acme/app", 12, &[requested(30, "sato")]);
            daemon.poll_once(&mut cache).expect("poll the request");
            fixture.wait_status("acme/app#12@30", Status::Failed);
        });
    });

    assert_eq!(fixture.started().len(), 1);
    assert_eq!(fixture.opened(), Vec::<String>::new());
    assert_eq!(
        fixture.count_calls(
            "レビューを開始できませんでした: the new review chat could not be confirmed"
        ),
        1
    );
    assert_eq!(
        review_record::load_chat(&fixture.paths, "acme/app", 12).expect("read the link"),
        None
    );
}

#[test]
fn automatic_send_leaves_an_unanswered_notification_of_another_pr_open() {
    let mut fixture = Fixture::new();
    fixture.config.max_notifications = 1;
    let closed = Mutex::new(Vec::new());
    let alerter = |call: &ToolCall<'_>| {
        let key = group_of(call);
        if key.starts_with("acme/app#12@") {
            return Ok(CODE_REVIEW.as_bytes().to_vec());
        }
        wait_for(|| call.stop.is_requested());
        closed.lock().expect("note the close").push(key);
        Err("alerter was stopped".to_owned())
    };

    let closed_before_the_send = fixture.with_daemon(
        &Setup {
            alerter: Some(&alerter),
            ..Setup::default()
        },
        |daemon, stop| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("baseline poll");
            notifying(daemon, stop, || {
                fixture.request("acme/app", 12, &[requested(30, "sato")]);
                daemon.poll_once(&mut cache).expect("poll the request");
                fixture.wait_status("acme/app#12@30", Status::Launched);
                fixture.link_chat("acme/app", 12, "review-chat");

                fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
                daemon.poll_once(&mut cache).expect("poll the other PR");
                fixture.wait_status("acme/app#1@10", Status::Notifying);

                fixture.request(
                    "acme/app",
                    12,
                    &[requested(30, "sato"), requested(31, "sato")],
                );
                daemon.poll_once(&mut cache).expect("poll the re-request");
                fixture.wait_status("acme/app#12@31", Status::Launched);
                closed.lock().expect("read the closes").clone()
            })
        },
    );

    assert!(
        closed_before_the_send.is_empty(),
        "{closed_before_the_send:?}"
    );
    assert_eq!(fixture.sent().len(), 1);
}

#[test]
fn re_request_of_a_linked_pr_without_an_earlier_review_asks_the_owner() {
    let fixture = Fixture::new();
    fixture.answer(CODE_REVIEW);
    fixture.link_chat("acme/app", 12, "review-chat");

    fixture.with_daemon(&Setup::default(), |daemon, stop| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("baseline poll");
        notifying(daemon, stop, || {
            fixture.request("acme/app", 12, &[requested(30, "sato")]);
            daemon.poll_once(&mut cache).expect("poll");
            fixture.wait_status("acme/app#12@30", Status::Launched);
        });
    });

    assert_eq!(fixture.count_calls("alerter "), 1);
    assert_eq!(
        fixture.sent(),
        [(
            "review-chat".to_owned(),
            fixture.worktree_prompt_at(HEAD, "acme/app#12@30")
        )]
    );
    assert_eq!(
        fixture.count_calls("再レビューを紐づけ済みのチャットへ送りました"),
        0,
        "a review the owner chose is not reported again"
    );
}

#[test]
fn failed_send_to_the_linked_chat_is_reported_without_a_new_chat_or_a_resend() {
    for (name, delivery, expected) in [
        (
            "not_sent",
            Delivery::NotSent("not_sent: no bridge".to_owned()),
            "could not send to chat review-chat: not_sent",
        ),
        (
            "unknown",
            Delivery::Unknown("unknown: no answer".to_owned()),
            "chat review-chat could not be confirmed",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.answer(CODE_REVIEW);
        fixture.set_delivery(delivery);

        let queued = fixture.with_daemon(&Setup::default(), |daemon, stop| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("baseline poll");
            notifying(daemon, stop, || {
                fixture.request("acme/app", 12, &[requested(30, "sato")]);
                daemon.poll_once(&mut cache).expect("poll the request");
                fixture.wait_status("acme/app#12@30", Status::Launched);
                fixture.link_chat("acme/app", 12, "review-chat");

                fixture.request(
                    "acme/app",
                    12,
                    &[requested(30, "sato"), requested(31, "sato")],
                );
                daemon.poll_once(&mut cache).expect("poll the re-request");
                fixture.wait_status("acme/app#12@31", Status::Failed);
            });
            daemon.poll_once(&mut cache).expect("poll again");
            daemon.queued_count()
        });

        assert_eq!(queued, 0, "case: {name}");
        assert_eq!(fixture.opened().len(), 1, "case: {name}");
        assert_eq!(fixture.sent().len(), 1, "case: {name}");
        assert_eq!(
            fixture.count_calls("再レビューを紐づけ済みのチャットへ送りました"),
            0,
            "case: {name}"
        );
        assert_eq!(
            fixture.count_calls("レビューを開始できませんでした: "),
            1,
            "case: {name}"
        );
        assert_eq!(fixture.count_calls(expected), 1, "case: {name}");
    }
}

#[test]
fn answer_other_than_a_choice_starts_nothing_and_does_not_come_back() {
    for (name, answer, expected) in [
        (
            "decline",
            r#"{"activationType":"closed","activationValue":"見送る"}"#,
            Status::Declined,
        ),
        (
            "timeout",
            r#"{"activationType":"timeout"}"#,
            Status::Timeout,
        ),
        (
            "reply",
            r#"{"activationType":"replied"}"#,
            Status::Dismissed,
        ),
    ] {
        let fixture = Fixture::new();
        fixture.answer(answer);

        let queued = fixture.with_daemon(&Setup::default(), |daemon, stop| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("baseline poll");
            notifying(daemon, stop, || {
                fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
                daemon.poll_once(&mut cache).expect("poll");
                fixture.wait_status("acme/app#1@10", expected);
            });
            daemon.poll_once(&mut cache).expect("poll again");
            daemon.queued_count()
        });

        assert_eq!(queued, 0, "case: {name}");
        assert!(!fixture.ran("git"), "case: {name}");
        assert!(fixture.opened().is_empty(), "case: {name}");
    }
}

#[test]
fn clicked_notification_opens_the_pr_and_asks_again() {
    let fixture = Fixture::new();
    let shown = AtomicUsize::new(0);
    let alerter = |_: &ToolCall<'_>| {
        let answer = match shown.fetch_add(1, Ordering::SeqCst) {
            0 => r#"{"activationType":"contentsClicked"}"#,
            _ => CODE_REVIEW,
        };
        Ok(answer.as_bytes().to_vec())
    };

    fixture.with_daemon(
        &Setup {
            alerter: Some(&alerter),
            ..Setup::default()
        },
        |daemon, stop| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("baseline poll");
            notifying(daemon, stop, || {
                fixture.request("acme/app", 12, &[requested(30, "sato")]);
                daemon.poll_once(&mut cache).expect("poll");
                fixture.wait_status("acme/app#12@30", Status::Launched);
            });
        },
    );

    assert_eq!(shown.load(Ordering::SeqCst), 2);
    assert_eq!(
        fixture.opened(),
        [
            "https://github.com/acme/app/pull/12".to_owned(),
            fixture.new_chat_at(HEAD, "acme/app#12@30"),
        ]
    );
}

#[test]
fn choice_is_saved_before_the_pull_it_launches_is_read() {
    let fixture = Fixture::new();
    fixture.answer(CODE_REVIEW);
    let paths = fixture.paths.clone();
    let saved = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&saved);
    // The saved state is what a restart during the read would recover from.
    fixture.answer_with("gh api repos/acme/app/pulls/12", move |_| {
        let state = review_record::load_state(&paths)
            .expect("read the state")
            .expect("a saved state");
        let request = &state.requests["acme/app#12@30"];
        seen.lock()
            .expect("note the state")
            .push((request.status, request.choice.clone()));
        Err("HTTP 502".to_owned())
    });

    fixture.with_daemon(&Setup::default(), |daemon, stop| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("baseline poll");
        notifying(daemon, stop, || {
            fixture.request("acme/app", 12, &[requested(30, "sato")]);
            daemon.poll_once(&mut cache).expect("poll");
            fixture.wait_status("acme/app#12@30", Status::Failed);
        });
    });

    assert_eq!(
        *saved.lock().expect("read the states"),
        [
            (Status::Notifying, None),
            (Status::Launching, Some("code".to_owned()))
        ],
        "the size is read before the owner answers, the head after the choice is saved"
    );
}

#[test]
fn failed_notification_is_queued_again_after_a_poll_interval() {
    let fixture = Fixture::new();
    fixture.answer_with("alerter", |_| {
        Err("alerter: exit status 1: no permission".to_owned())
    });
    let paused = Mutex::new(Vec::new());
    let pause = |wait| {
        paused.lock().expect("note the wait").push(wait);
        true
    };

    fixture.with_daemon(
        &Setup {
            pause: Pause::With(&pause),
            ..Setup::default()
        },
        |daemon, stop| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("baseline poll");
            notifying(daemon, stop, || {
                fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
                daemon.poll_once(&mut cache).expect("poll");
                wait_for(|| {
                    fixture.state().requests["acme/app#1@10"]
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("no permission"))
                });
            });
        },
    );

    let paused = paused.into_inner().expect("read the waits");

    assert!(paused.contains(&Duration::from_secs(30)), "{paused:?}");
}

#[test]
fn api_failure_keeps_polling_with_a_delay_doubling_up_to_fifteen_minutes() {
    let fixture = Fixture::new();
    fixture.answer_with("gh api --paginate -X GET search/issues", |_| {
        Err("HTTP 403: API rate limit exceeded".to_owned())
    });
    let delays = Mutex::new(Vec::new());
    let pause = |delay| {
        let mut delays = delays.lock().expect("note the delay");
        delays.push(delay);
        delays.len() < 6
    };

    let ended = fixture.with_daemon(
        &Setup {
            pause: Pause::With(&pause),
            ..Setup::default()
        },
        |daemon, _| daemon.poll_loop(),
    );

    assert_eq!(ended, Ok(()));
    assert_eq!(
        delays.into_inner().expect("read the delays"),
        [60, 120, 240, 480, 900, 900].map(Duration::from_secs)
    );
    assert!(
        fixture
            .state()
            .last_error
            .is_some_and(|error| error.contains("rate limit"))
    );
}

#[test]
fn oldest_notification_is_closed_for_a_new_request() {
    for (name, late, slow_close) in [
        ("new_request_while_three_are_shown", true, false),
        // alerter takes a while to close, and wake-ups meanwhile must not close another one.
        ("four_queued_and_wake_ups_while_closing", false, true),
    ] {
        let fixture = Fixture::new();
        let closed = Mutex::new(Vec::new());
        let closing = AtomicBool::new(false);
        let released = AtomicBool::new(false);
        let alerter = |call: &ToolCall<'_>| {
            let key = group_of(call);
            if key.starts_with("acme/app#4@") {
                return Ok(br#"{"activationType":"closed"}"#.to_vec());
            }
            wait_for(|| call.stop.is_requested());
            closed.lock().expect("note the close").push(key);
            if slow_close {
                closing.store(true, Ordering::SeqCst);
                wait_for(|| released.load(Ordering::SeqCst));
            }
            Err("alerter was stopped".to_owned())
        };

        let closed_before_the_fourth = fixture.with_daemon(
            &Setup {
                alerter: Some(&alerter),
                ..Setup::default()
            },
            |daemon, stop| {
                let mut cache = PrCache::new();
                daemon.poll_once(&mut cache).expect("baseline poll");
                let queued = if late { 3 } else { 4 };
                for number in 1..=queued {
                    fixture.request("acme/app", number, &[requested(number * 10, "tanaka")]);
                }
                daemon.poll_once(&mut cache).expect("poll");
                notifying(daemon, stop, || {
                    if late {
                        fixture.wait_status("acme/app#3@30", Status::Notifying);
                        fixture.request("acme/app", 4, &[requested(40, "tanaka")]);
                        daemon.poll_once(&mut cache).expect("poll the new request");
                    }
                    if slow_close {
                        wait_for(|| closing.load(Ordering::SeqCst));
                        for _ in 0..5 {
                            daemon.poll_once(&mut cache).expect("poll while closing");
                            thread::sleep(Duration::from_millis(10));
                        }
                        released.store(true, Ordering::SeqCst);
                    }
                    // The fourth is shown only after the closed one exits, so any extra close happened before this.
                    fixture.wait_status("acme/app#4@40", Status::Declined);
                    closed.lock().expect("read the closes").clone()
                })
            },
        );

        assert_eq!(closed_before_the_fourth, ["acme/app#1@10"], "case: {name}");
        assert_eq!(
            fixture.status("acme/app#1@10"),
            Status::Replaced,
            "case: {name}"
        );
    }
}

#[test]
fn stop_closes_a_shown_notification_and_leaves_it_to_be_shown_again() {
    let fixture = Fixture::new();
    fixture.save_queued(&[(1, 10)]);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    let shown = AtomicBool::new(false);
    let alerter = |call: &ToolCall<'_>| {
        shown.store(true, Ordering::SeqCst);
        wait_for(|| call.stop.is_requested());
        Err("alerter was stopped".to_owned())
    };

    let (ended, waited) = fixture.with_daemon(
        &Setup {
            alerter: Some(&alerter),
            pause: Pause::Real,
            ..Setup::default()
        },
        |daemon, stop| {
            thread::scope(|scope| {
                let run = scope.spawn(|| daemon.run());
                wait_for(|| shown.load(Ordering::SeqCst));
                let requested_at = Instant::now();
                stop.request();
                let ended = run.join().expect("join the daemon");
                (ended, requested_at.elapsed())
            })
        },
    );

    assert_eq!(ended, Ok(()));
    assert!(
        waited < Duration::from_secs(2),
        "stopped {waited:?} after the request"
    );
    assert_eq!(fixture.status("acme/app#1@10"), Status::Notifying);
    assert_eq!(fixture.opened(), Vec::<String>::new());
}

#[test]
fn replaced_program_ends_the_daemon_before_the_next_poll() {
    let fixture = Fixture::new();
    let run = |call: &ToolCall<'_>| fixture.run(call);
    let send = |thread: &str, prompt: &str, _: &StopRequest| fixture.deliver(thread, prompt);
    let create = |chat: &NewChat<'_>, _: &StopRequest| fixture.create(chat);
    let tools = fixture.tools(&run, &send, &create);
    let stop = StopRequest::default();
    let zone = TimeZone::UTC;
    let daemon = Daemon::new(
        DaemonDeps {
            tools: &tools,
            paths: &fixture.paths,
            log: &|_| {},
            now: &Timestamp::now,
            zone: &zone,
            pause: &|_| true,
            stop: &stop,
            replaced: Some(&|| true),
            run: "run-1",
        },
        ReviewState::default(),
    );

    let ended = daemon.run();

    assert_eq!(ended, Err(REPLACED.to_owned()));
    assert!(stop.is_requested(), "the notify loop must end too");
    assert!(!fixture.ran("gh"), "no poll may run on a replaced program");
}

#[test]
fn batch_mode_queues_new_requests_without_notifying_them() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[]);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    let now = || tokyo("2026-11-18T09:00:00");

    let ended = fixture.with_daemon(
        &Setup {
            pause: Pause::Real,
            now: Some(&now),
            ..Setup::default()
        },
        |daemon, stop| {
            thread::scope(|scope| {
                let run = scope.spawn(|| daemon.run());
                wait_for(|| fixture.ran("gh api --paginate -X GET notifications"));
                thread::sleep(Duration::from_millis(200));
                stop.request();
                run.join().expect("join the daemon")
            })
        },
    );

    assert_eq!(ended, Ok(()));
    assert_eq!(fixture.count_calls("alerter "), 0);
    assert_eq!(fixture.status("acme/app#1@10"), Status::Queued);
}

#[test]
fn scheduled_batch_waits_for_the_first_successful_poll_after_restart() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(2, 20)]);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    fixture.answer_with("gh api --paginate -X GET search/issues", |_| {
        Err("HTTP 502".to_owned())
    });
    let now = || tokyo("2026-11-18T10:51:00");
    let setup = Setup {
        now: Some(&now),
        ..Setup::default()
    };

    fixture.with_daemon(&setup, |daemon, _| {
        let mut cache = PrCache::new();
        daemon.batch_once();
        assert_eq!(fixture.state().last_batch, None);

        assert!(daemon.poll_once(&mut cache).is_err());
        daemon.batch_once();
        assert_eq!(fixture.state().last_batch, None);

        fixture.overrides.lock().expect("clear failure").clear();
        daemon.poll_once(&mut cache).expect("poll after failure");
        daemon.batch_once();
        daemon.batch_once();
    });

    assert_eq!(fixture.status("acme/app#1@10"), Status::Launched);
    assert_eq!(fixture.status("acme/app#2@20"), Status::Withdrawn);
    assert_eq!(fixture.opened().len(), 1);
    assert_eq!(
        fixture.state().last_batch,
        Some(tokyo("2026-11-18T10:50:00"))
    );
}

#[test]
fn first_poll_keeps_existing_requests_as_the_baseline() {
    let fixture = Fixture::batched();
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    let now = || tokyo("2026-11-18T10:51:00");

    fixture.with_daemon(
        &Setup {
            now: Some(&now),
            ..Setup::default()
        },
        |daemon, _| {
            let mut cache = PrCache::new();
            daemon.batch_once();
            daemon.poll_once(&mut cache).expect("baseline poll");
            daemon.batch_once();
        },
    );

    assert_eq!(fixture.status("acme/app#1@10"), Status::Baseline);
    assert_eq!(fixture.opened(), Vec::<String>::new());
}

#[test]
fn scheduled_batch_starts_my_reviews_and_reports_the_others_at_the_ready_time() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(1, 10), (2, 20), (3, 30), (4, 40)]);
    for number in 1..=4 {
        fixture.request("acme/app", number, &[requested(number * 10, "tanaka")]);
    }
    fixture.answer_with("gh api --paginate repos/acme/app/pulls/2/reviews", |_| {
        Ok(br#"[{"user":{"login":"sato","type":"User"},"state":"APPROVED"}]"#.to_vec())
    });
    fixture.set_live_of(3, live("open", &["me", "sato", "suzuki"], &[]));
    fixture.answer_with("gh api --paginate repos/acme/app/pulls/4/reviews", |_| {
        Err("HTTP 502".to_owned())
    });
    let clock = Mutex::new(tokyo("2026-11-18T10:51:00"));
    let now = || *clock.lock().expect("read the clock");
    let setup = Setup {
        now: Some(&now),
        ..Setup::default()
    };

    fixture.with_daemon(&setup, |daemon, _| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("poll before the batch");
        daemon.batch_once();
    });
    *clock.lock().expect("move the clock") = tokyo("2026-11-18T10:55:00");
    let shown_before_the_ready_time = fixture.with_daemon(&setup, |daemon, _| {
        daemon.batch_once();
        let shown = fixture.count_calls("osascript ");
        *clock.lock().expect("move the clock") = tokyo("2026-11-18T11:00:00");
        daemon.batch_once();
        daemon.batch_once();
        shown
    });

    let statuses = [
        "acme/app#1@10",
        "acme/app#2@20",
        "acme/app#3@30",
        "acme/app#4@40",
    ]
    .map(|key| fixture.status(key));

    assert_eq!(
        statuses,
        [
            Status::Launched,
            Status::Reported,
            Status::Reported,
            Status::Launched
        ]
    );
    assert_eq!(
        fixture.state().last_batch,
        Some(tokyo("2026-11-18T10:50:00"))
    );
    assert_eq!(shown_before_the_ready_time, 0);
    assert_eq!(fixture.count_calls("alerter "), 0);
    assert_eq!(fixture.count_calls("osascript "), 1, "the slot runs once");
    assert_eq!(fixture.count_calls("レビュー 4件"), 1);
    assert_eq!(fixture.state().pending_digests, []);
}

#[test]
fn batch_is_reported_in_a_chat_that_links_each_review_chat() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(1, 10)]);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    fixture.set_creation(Created::Started("review-chat".to_owned()));
    let now = || tokyo("2026-11-18T11:30:00");

    fixture.with_daemon(
        &Setup {
            now: Some(&now),
            ..Setup::default()
        },
        |daemon, _| {
            let mut cache = PrCache::new();
            daemon.poll_once(&mut cache).expect("poll before the batch");
            daemon.batch_once();
        },
    );

    let started = fixture.started();
    let titles = started
        .iter()
        .map(|(title, _)| title.as_str())
        .collect::<Vec<_>>();

    assert_eq!(titles, ["Review｜T PR#1", "レビュー報告｜11/18 11:00"]);
    let (_, report) = &started[1];
    assert!(
        report.contains("- [#1 PR 1](https://github.com/acme/app/pull/1) スレッドID review-chat、依頼ID acme/app#1@10"),
        "{report}"
    );
    assert_eq!(fixture.count_calls("osascript "), 0);
    assert_eq!(fixture.state().pending_digests, []);
}

#[test]
fn batch_notification_cut_short_by_a_stop_is_shown_once_after_the_restart() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(1, 10)]);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    let now = || tokyo("2026-11-18T11:30:00");
    let setup = Setup {
        now: Some(&now),
        ..Setup::default()
    };
    fixture.answer_with("osascript", |call| {
        call.stop.request();
        Err("stopped before osascript started".to_owned())
    });

    fixture.with_daemon(&setup, |daemon, _| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("poll before the batch");
        daemon.batch_once();
    });
    let kept = fixture.state().pending_digests.len();
    fixture.overrides.lock().expect("drop the stop").clear();
    fixture.with_daemon(&setup, |daemon, _| {
        daemon.batch_once();
        daemon.batch_once();
    });

    assert_eq!(kept, 1);
    assert_eq!(fixture.count_calls("osascript "), 2);
    assert_eq!(fixture.state().pending_digests, []);
    assert_eq!(fixture.opened().len(), 1, "launched once");
}

#[test]
fn missed_slot_runs_once_and_not_again_after_a_restart() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(1, 10)]);
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    let now = || tokyo("2026-11-18T13:00:00");
    let setup = Setup {
        now: Some(&now),
        ..Setup::default()
    };

    fixture.with_daemon(&setup, |daemon, _| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("poll before the batch");
        daemon.batch_once();
    });
    fixture.request("acme/app", 5, &[requested(50, "sato")]);
    fixture.with_daemon(&setup, |daemon, _| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("poll the new request");
        daemon.batch_once();
    });

    assert_eq!(fixture.status("acme/app#1@10"), Status::Launched);
    assert_eq!(fixture.status("acme/app#5@50"), Status::Queued);
    assert_eq!(fixture.count_calls("osascript "), 1);
}

#[test]
fn stop_during_a_batch_leaves_the_later_requests_queued() {
    let mut fixture = Fixture::batched();
    let web = fixture.home.path().join("src").join("web");
    fixture
        .config
        .repositories
        .insert("acme/web".to_owned(), web);
    fixture.save_queued_in(&[("acme/app", 1, 10), ("acme/web", 2, 20)]);
    fixture.answer_with("gh api repos/acme/app/pulls/1", |call| {
        call.stop.request();
        Err("stopped".to_owned())
    });
    review_record::request_now(&fixture.paths, &NowRequest { pr: None }, Timestamp::now())
        .expect("ask for the batch");

    fixture.take_selections();

    assert_eq!(
        ["acme/app#1@10", "acme/web#2@20"].map(|key| fixture.status(key)),
        [Status::Queued, Status::Queued]
    );
    assert!(fixture.opened().is_empty() && fixture.started().is_empty());
}

#[test]
fn batches_check_the_current_request_before_starting() {
    for case in [
        "valid",
        "withdrawn",
        "re_requested",
        "closed",
        "pull_error",
        "events_error",
    ] {
        let fixture = Fixture::batched();
        fixture.save_queued(&[(12, 30)]);
        fixture.request("acme/app", 12, &[requested(30, "sato")]);
        let now = || tokyo("2026-11-18T10:51:00");

        fixture.with_daemon(
            &Setup {
                now: Some(&now),
                ..Setup::default()
            },
            |daemon, _| {
                let mut cache = PrCache::new();
                daemon.poll_once(&mut cache).expect("poll before the batch");

                match case {
                    "withdrawn" => fixture.set_live(live("open", &[], &[])),
                    "re_requested" => fixture.request(
                        "acme/app",
                        12,
                        &[requested(30, "sato"), requested(31, "sato")],
                    ),
                    "closed" => fixture.set_live(live("closed", &["me"], &[])),
                    "pull_error" => fixture.answer_with("gh api repos/acme/app/pulls/12", |_| {
                        Err("HTTP 502".to_owned())
                    }),
                    "events_error" => fixture
                        .answer_with("gh api --paginate repos/acme/app/issues/12/events", |_| {
                            Err("HTTP 502".to_owned())
                        }),
                    _ => {}
                }

                daemon.batch_once();
            },
        );

        assert_eq!(
            fixture.status("acme/app#12@30"),
            if case == "valid" {
                Status::Launched
            } else {
                Status::Queued
            },
            "{case}"
        );
        assert_eq!(
            fixture.opened().len(),
            usize::from(case == "valid"),
            "{case}"
        );

        if matches!(case, "pull_error" | "events_error") {
            fixture.select("retry", &["acme/app#12@30"]);
            fixture.take_selections();

            assert!(matches!(
                fixture.selection("retry").outcomes.get("acme/app#12@30"),
                Some(SelectedOutcome::Failed { .. })
            ));

            fixture.overrides.lock().expect("restore GitHub").clear();
            fixture.set_live(live("open", &[], &[]));
            review_record::request_now(&fixture.paths, &NowRequest { pr: None }, Timestamp::now())
                .expect("retry the batch");
            fixture.take_selections();

            assert_eq!(fixture.status("acme/app#12@30"), Status::Queued);
            assert!(
                fixture.opened().is_empty(),
                "withdrawal after recovery must not start"
            );
        }
    }
}

#[test]
fn claim_refuses_a_newer_request_added_after_validation() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(12, 30)]);
    fixture.request("acme/app", 12, &[requested(30, "sato")]);
    fixture.with_daemon(&Setup::default(), |daemon, _| {
        assert!(daemon.check_selected("acme/app#12@30", "me").is_ok());
        let mut state = daemon.lock_state();
        let mut newer = state.requests["acme/app#12@30"].clone();
        newer.found.key = "acme/app#12@31".to_owned();
        newer.first_seen = newer
            .first_seen
            .checked_add(SignedDuration::from_secs(1))
            .expect("later");
        state.requests.insert(newer.found.key.clone(), newer);
        drop(state);
        assert!(matches!(
            daemon.claim_selected("acme/app#12@30"),
            Err(SelectedOutcome::NotQueued { newer: Some(_), .. })
        ));
    });

    assert_eq!(fixture.opened(), [] as [String; 0]);
}

#[test]
fn review_now_starts_the_queued_requests_or_one_pr_whatever_its_reviewers() {
    for (name, pr, expected) in [
        ("queued", None, [Status::Launched, Status::Reported]),
        (
            "one_reported_pr",
            Some("acme/app#2"),
            [Status::Queued, Status::Launched],
        ),
    ] {
        let fixture = Fixture::batched();
        fixture.save_queued(&[(1, 10), (2, 20)]);
        fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
        let mut state = fixture.state();
        state
            .requests
            .get_mut("acme/app#2@20")
            .expect("request")
            .status = Status::Reported;
        review_record::save_state(&fixture.paths, &state).expect("save the state");
        fixture.set_live_of(2, live("open", &["me", "sato", "suzuki"], &[]));
        // A Saturday, so no scheduled batch runs beside the request.
        let now = || tokyo("2026-11-21T12:00:00");
        review_record::request_now(
            &fixture.paths,
            &NowRequest {
                pr: pr.map(str::to_owned),
            },
            Timestamp::now(),
        )
        .expect("ask for the review");

        fixture.with_daemon(
            &Setup {
                now: Some(&now),
                ..Setup::default()
            },
            |daemon, _| daemon.batch_once(),
        );

        let statuses = ["acme/app#1@10", "acme/app#2@20"].map(|key| fixture.status(key));
        assert_eq!(statuses, expected, "case: {name}");
        assert_eq!(fixture.count_calls("osascript "), 1, "case: {name}");
        assert_eq!(
            review_record::take_now_requests(&fixture.paths)
                .expect("read the requests")
                .len(),
            0,
            "case: {name}"
        );
    }
}

#[test]
fn selection_starts_only_its_queued_requests_by_the_batch_rules_and_records_each_outcome() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(1, 10), (2, 20), (3, 30), (3, 31), (4, 40), (5, 50)]);
    let mut state = fixture.state();
    state
        .requests
        .get_mut("acme/app#2@20")
        .expect("request")
        .status = Status::Launched;
    review_record::save_state(&fixture.paths, &state).expect("save the state");
    fixture.set_live_of(4, live("open", &["me", "sato", "suzuki"], &[]));
    fixture.set_creation(Created::Started("chat-1".to_owned()));
    fixture.request("acme/app", 1, &[requested(10, "tanaka")]);
    fixture.request("acme/app", 4, &[requested(40, "tanaka")]);
    let keys = [
        "acme/app#1@10",
        "acme/app#1@10",
        "acme/app#2@20",
        "acme/app#3@30",
        "acme/app#4@40",
        "acme/app#9@90",
    ];
    // A Saturday, so no scheduled batch runs beside the selection.
    let now = || tokyo("2026-11-21T12:00:00");
    let setup = Setup {
        now: Some(&now),
        ..Setup::default()
    };

    fixture.select("first", &keys);
    fixture.with_daemon(&setup, |daemon, _| daemon.batch_once());
    fixture.select("again", &keys[..1]);
    fixture.with_daemon(&setup, |daemon, _| daemon.batch_once());

    let first = review_record::load_selection(&fixture.paths, "first")
        .expect("read the selection")
        .expect("a recorded selection");

    assert!(first.complete);
    assert_eq!(first.keys.len(), 5, "a key chosen twice is handled once");
    assert_eq!(
        first.outcomes,
        BTreeMap::from([
            (
                "acme/app#1@10".to_owned(),
                SelectedOutcome::Started {
                    thread: "chat-1".to_owned()
                }
            ),
            (
                "acme/app#2@20".to_owned(),
                SelectedOutcome::NotQueued {
                    status: Some(Status::Launched),
                    newer: None
                }
            ),
            (
                "acme/app#3@30".to_owned(),
                SelectedOutcome::NotQueued {
                    status: Some(Status::Queued),
                    newer: Some("acme/app#3@31".to_owned())
                }
            ),
            (
                "acme/app#4@40".to_owned(),
                SelectedOutcome::Reported {
                    reason: ReportReason::ManyReviewers
                }
            ),
            (
                "acme/app#9@90".to_owned(),
                SelectedOutcome::NotQueued {
                    status: None,
                    newer: None
                }
            ),
        ])
    );
    let again = review_record::load_selection(&fixture.paths, "again")
        .expect("read the selection")
        .expect("a recorded selection");
    assert_eq!(
        again.outcomes.get("acme/app#1@10"),
        Some(&SelectedOutcome::NotQueued {
            status: Some(Status::Launched),
            newer: None
        })
    );
    assert_eq!(fixture.started().len(), 1, "one review of the chosen PR");
    assert_eq!(
        ["acme/app#3@31", "acme/app#5@50"].map(|key| fixture.status(key)),
        [Status::Queued, Status::Queued],
        "requests not chosen stay for the scheduled batch"
    );
    assert_eq!(
        fixture.count_calls("osascript "),
        0,
        "no batch notification"
    );
    assert_eq!(fixture.state().pending_digests, [], "no batch report");
}

#[test]
fn selection_checks_github_again_and_starts_nothing_github_no_longer_asks_of_me() {
    let first = requested(30, "sato");
    for (name, live, events, expected) in [
        (
            "withdrawn",
            live("open", &[], &[]),
            Some(vec![first.clone()]),
            Some(SelectedOutcome::NotQueued {
                status: Some(Status::Withdrawn),
                newer: None,
            }),
        ),
        (
            "re_requested",
            live("open", &["me"], &[]),
            Some(vec![first, requested(31, "sato")]),
            Some(SelectedOutcome::NotQueued {
                status: None,
                newer: Some("acme/app#12@31".to_owned()),
            }),
        ),
        // `None` expects a failure to check, which leaves the request queued.
        ("events_unreadable", live("open", &["me"], &[]), None, None),
    ] {
        let fixture = Fixture::batched();
        fixture.save_queued(&[(12, 30)]);
        fixture.set_live(live);
        if let Some(events) = &events {
            fixture.request("acme/app", 12, events);
        }

        fixture.select("one", &["acme/app#12@30"]);
        fixture.take_selections();

        let outcome = fixture
            .selection("one")
            .outcomes
            .get("acme/app#12@30")
            .cloned();
        match &expected {
            Some(expected) => assert_eq!(outcome.as_ref(), Some(expected), "case: {name}"),
            None => assert!(
                matches!(&outcome, Some(SelectedOutcome::Failed { error, thread: None })
                    if error.starts_with("could not check the request on GitHub, so it stays queued")),
                "case: {name}: {outcome:?}"
            ),
        }
        assert_eq!(
            fixture.status("acme/app#12@30"),
            Status::Queued,
            "case: {name}"
        );
        assert!(fixture.opened().is_empty(), "case: {name}");
    }
}

#[test]
fn restart_closes_a_selection_its_run_left_open_without_starting_it_again() {
    for (name, in_flight_status, accepted, expected_in_flight) in [
        (
            "launch_may_have_happened",
            Status::Launching,
            true,
            SelectedOutcome::Unconfirmed,
        ),
        (
            "claimed_before_the_launch",
            Status::Notifying,
            true,
            SelectedOutcome::Stopped,
        ),
        (
            "taken_but_not_accepted",
            Status::Queued,
            false,
            SelectedOutcome::Stopped,
        ),
    ] {
        let fixture = Fixture::batched();
        fixture.save_queued(&[(1, 10), (2, 20), (3, 30)]);
        for (number, event) in [(1, 10), (2, 20), (3, 30)] {
            fixture.request("acme/app", number, &[requested(event, "sato")]);
        }
        let mut state = fixture.state();
        state
            .requests
            .get_mut("acme/app#2@20")
            .expect("request")
            .status = in_flight_status;
        review_record::save_state(&fixture.paths, &state).expect("save the state");
        let keys = ["acme/app#1@10", "acme/app#2@20", "acme/app#3@30"].map(str::to_owned);
        let mut record = SelectionRecord {
            run: "run-0".to_owned(),
            accepted,
            ..SelectionRecord::of(&keys)
        };
        if accepted {
            record.outcomes.insert(
                keys[0].clone(),
                SelectedOutcome::Started {
                    thread: "chat-1".to_owned(),
                },
            );
            record.in_flight = Some(keys[1].clone());
        }
        review_record::save_selection(&fixture.paths, "old", &record).expect("save it");
        let now = || tokyo("2026-11-21T12:00:00");

        fixture.with_daemon(
            &Setup {
                now: Some(&now),
                ..Setup::default()
            },
            |daemon, _| {
                daemon.recover().expect("recover");
                daemon.recover().expect("recover again");
                daemon.batch_once();
            },
        );

        let closed = fixture.selection("old");
        assert!(
            closed.complete && closed.in_flight.is_none(),
            "case: {name}"
        );
        assert_eq!(closed.accepted, accepted, "case: {name}");
        let started = SelectedOutcome::Started {
            thread: "chat-1".to_owned(),
        };
        let first = if accepted {
            &started
        } else {
            &SelectedOutcome::Stopped
        };
        assert_eq!(closed.outcomes.get(&keys[0]), Some(first), "case: {name}");
        assert_eq!(
            closed.outcomes.get(&keys[1]),
            Some(&expected_in_flight),
            "case: {name}"
        );
        assert_eq!(
            closed.outcomes.get(&keys[2]),
            Some(&SelectedOutcome::Stopped),
            "case: {name}"
        );
        let untouched = if accepted { &keys[2..] } else { &keys[..] };
        for key in untouched {
            assert_eq!(fixture.status(key), Status::Queued, "case: {name}: {key}");
        }
        assert!(
            fixture.opened().is_empty() && fixture.started().is_empty(),
            "case: {name}"
        );
    }
}

#[test]
fn re_request_while_the_reviews_are_read_keeps_a_selected_request_from_starting() {
    let newer = Some("acme/app#12@31".to_owned());
    for (name, polled, expected) in [
        (
            "polled",
            true,
            SelectedOutcome::NotQueued {
                status: Some(Status::Withdrawn),
                newer: newer.clone(),
            },
        ),
        (
            "only_on_github",
            false,
            SelectedOutcome::NotQueued {
                status: None,
                newer,
            },
        ),
    ] {
        let fixture = Fixture::batched();
        fixture.save_queued(&[(12, 30)]);
        // Seen before the test's clock, so a request the poll adds is the later one.
        let mut state = fixture.state();
        state
            .requests
            .get_mut("acme/app#12@30")
            .expect("request")
            .first_seen = tokyo("2026-11-20T12:00:00");
        review_record::save_state(&fixture.paths, &state).expect("save the state");
        fixture.request("acme/app", 12, &[requested(30, "sato")]);
        let looking = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let (looked, release) = (Arc::clone(&looking), Arc::clone(&released));
        // A poll never reads the reviews, so holding them holds only the selection.
        fixture.answer_with(
            "gh api --paginate repos/acme/app/pulls/12/reviews",
            move |_| {
                looked.store(true, Ordering::SeqCst);
                wait_for(|| release.load(Ordering::SeqCst));
                Ok(b"[]".to_vec())
            },
        );
        fixture.select("one", &["acme/app#12@30"]);
        let now = || tokyo("2026-11-21T12:00:00");

        fixture.with_daemon(
            &Setup {
                now: Some(&now),
                ..Setup::default()
            },
            |daemon, _| {
                let mut cache = PrCache::new();
                thread::scope(|scope| {
                    let batch = scope.spawn(|| daemon.batch_once());
                    wait_for(|| looking.load(Ordering::SeqCst));
                    fixture.request(
                        "acme/app",
                        12,
                        &[requested(30, "sato"), requested(31, "sato")],
                    );
                    if polled {
                        daemon
                            .poll_once(&mut cache)
                            .expect("poll during the lookup");
                    }
                    released.store(true, Ordering::SeqCst);
                    batch.join().expect("join the batch");
                });
            },
        );

        assert_eq!(
            fixture.selection("one").outcomes.get("acme/app#12@30"),
            Some(&expected),
            "case: {name}"
        );
        assert!(
            fixture.opened().is_empty() && fixture.started().is_empty(),
            "case: {name}"
        );
    }
}

#[test]
fn selected_request_whose_head_a_newer_one_began_reviewing_is_only_reported() {
    let fixture = Fixture::batched();
    fixture.save_queued(&[(12, 10), (12, 20)]);
    let mut state = fixture.state();
    let newer = state.requests.get_mut("acme/app#12@20").expect("request");
    newer.status = Status::Launched;
    newer.review_started = true;
    newer.head_sha = Some(HEAD.to_owned());
    review_record::save_state(&fixture.paths, &state).expect("save the state");
    fixture.request("acme/app", 12, &[requested(10, "tanaka")]);
    fixture.select("one", &["acme/app#12@10"]);

    fixture.take_selections();

    assert!(fixture.opened().is_empty() && fixture.started().is_empty());
    assert_eq!(fixture.status("acme/app#12@10"), Status::Reported);
    assert_eq!(
        fixture.selection("one").outcomes.get("acme/app#12@10"),
        Some(&SelectedOutcome::Reported {
            reason: ReportReason::AlreadyReviewed
        })
    );
}

#[test]
fn confirmed_new_chat_whose_link_failed_still_keeps_the_older_request_from_a_second_chat() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::batched();
    fixture.save_queued(&[(12, 10), (12, 20)]);
    fixture.request("acme/app", 12, &[requested(20, "tanaka")]);
    fixture.set_creation(Created::Started("chat-1".to_owned()));
    let mut state = fixture.state();
    state
        .requests
        .get_mut("acme/app#12@10")
        .expect("request")
        .status = Status::Withdrawn;
    review_record::save_state(&fixture.paths, &state).expect("save the state");
    let chats = fixture.paths.state.join("chats");
    std::fs::create_dir_all(&chats).expect("create the links");
    std::fs::set_permissions(&chats, std::fs::Permissions::from_mode(0o500)).expect("block it");
    let batch = || {
        review_record::request_now(&fixture.paths, &NowRequest { pr: None }, Timestamp::now())
            .expect("ask for the batch");
        fixture.take_selections();
    };

    batch();
    let mut state = fixture.state();
    state
        .requests
        .get_mut("acme/app#12@10")
        .expect("request")
        .status = Status::Queued;
    review_record::save_state(&fixture.paths, &state).expect("save the state");
    fixture.request("acme/app", 12, &[requested(10, "tanaka")]);
    batch();

    std::fs::set_permissions(&chats, std::fs::Permissions::from_mode(0o700)).expect("restore");
    let failed = fixture.state().requests["acme/app#12@20"].clone();

    assert_eq!(failed.status, Status::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("started in chat chat-1")),
        "{failed:?}"
    );
    assert!(failed.review_started);
    assert_eq!(fixture.status("acme/app#12@10"), Status::Reported);
    let reviews = fixture
        .started()
        .into_iter()
        .filter(|(title, _)| title.starts_with("Review｜"))
        .count();
    assert_eq!(reviews, 1, "no second chat");
}

#[test]
fn poll_without_batches_keeps_naming_the_latest_event_without_reading_the_reviewers() {
    let mut fixture = Fixture::new();
    fixture.config.teams = vec!["acme/backend".to_owned()];
    fixture.set_live(live("open", &["me"], &[]));
    let direct = requested(10, "tanaka");
    let team =
        json!({"id": 20, "event": "review_requested", "requested_team": {"slug": "backend"}})
            .to_string();
    let removed =
        json!({"id": 21, "event": "review_request_removed", "requested_team": {"slug": "backend"}})
            .to_string();

    fixture.with_daemon(&Setup::default(), |daemon, _| {
        let mut cache = PrCache::new();
        daemon.poll_once(&mut cache).expect("baseline poll");
        fixture.request("acme/app", 12, &[direct.clone(), team.clone()]);
        daemon.poll_once(&mut cache).expect("poll both requests");
        fixture.request("acme/app", 12, &[direct, team, removed]);
        daemon
            .poll_once(&mut cache)
            .expect("poll after the team's removal");
        daemon.poll_once(&mut cache).expect("poll unchanged PR");
    });

    let keys = fixture.state().requests.into_keys().collect::<Vec<_>>();
    assert_eq!(keys, ["acme/app#12@20"]);
    let events = "gh api --paginate repos/acme/app/issues/12/events";
    assert_eq!(fixture.count_calls(events), 2);
    assert_eq!(
        fixture.calls_starting("gh api repos/acme/app/pulls/12"),
        Vec::<String>::new()
    );

    // Restarted with batches while the PR is unchanged, so only the restart makes the cached event 20 be read again.
    fixture.config.batches = Fixture::batched().config.batches;
    fixture.with_daemon(&Setup::default(), |daemon, _| {
        let mut cache = PrCache::new();
        daemon.recover().expect("recover on the restart");
        daemon
            .poll_once(&mut cache)
            .expect("poll after the restart");
    });
    let queued = queue(&fixture.state())
        .into_iter()
        .map(|entry| entry.key)
        .collect::<Vec<_>>();

    assert_eq!(fixture.count_calls(events), 3);
    assert_eq!(queued, ["acme/app#12@10"]);
    assert_eq!(fixture.status("acme/app#12@20"), Status::Withdrawn);
}

#[test]
fn selection_result_lost_to_failed_writes_is_saved_later_without_a_second_launch() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::batched();
    fixture.save_queued(&[(12, 30)]);
    fixture.request("acme/app", 12, &[requested(30, "sato")]);
    fixture.set_creation(Created::Started("chat-1".to_owned()));
    let selections = fixture.paths.state.join("selections");
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("set the mode");
    };
    let blocked = selections.clone();
    // Every write of the selection after the chat starts fails until the directory is writable again.
    *fixture.on_create.lock().expect("set the hook") = Some(Box::new(move || {
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500))
            .expect("block the selection");
    }));
    fixture.select("one", &["acme/app#12@30"]);
    let now = || tokyo("2026-11-21T12:00:00");

    let (lost, saved) = fixture.with_daemon(
        &Setup {
            now: Some(&now),
            ..Setup::default()
        },
        |daemon, _| {
            daemon.batch_once();
            let lost = fixture.selection("one");
            mode(&selections, 0o700);
            daemon.batch_once();
            (lost, fixture.selection("one"))
        },
    );

    assert!(lost.accepted && !lost.complete, "{lost:?}");
    assert_eq!(lost.in_flight.as_deref(), Some("acme/app#12@30"));
    assert!(saved.complete && saved.in_flight.is_none(), "{saved:?}");
    assert_eq!(
        saved.outcomes.get("acme/app#12@30"),
        Some(&SelectedOutcome::Started {
            thread: "chat-1".to_owned()
        })
    );
    assert_eq!(fixture.started().len(), 1, "launched once");
}

#[test]
fn selection_whose_acceptance_cannot_be_written_starts_nothing_and_stays_waiting() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::batched();
    fixture.save_queued(&[(12, 30)]);
    fixture.request("acme/app", 12, &[requested(30, "sato")]);
    fixture.select("one", &["acme/app#12@30"]);
    let selections = fixture.paths.state.join("selections");
    let permissions = |mode| {
        std::fs::set_permissions(&selections, std::fs::Permissions::from_mode(mode))
            .expect("set the mode");
    };
    // A directory that cannot be written to makes the acceptance's atomic replacement fail.
    permissions(0o500);

    fixture.take_selections();

    permissions(0o700);
    let waiting = fixture.selection("one");

    assert!(!waiting.accepted && !waiting.complete);
    assert_eq!(fixture.status("acme/app#12@30"), Status::Queued);
    assert!(fixture.opened().is_empty() && fixture.started().is_empty());
}

#[test]
fn poll_in_batch_mode_clears_the_github_notifications_of_requested_prs() {
    for (name, batched, expected) in [
        (
            "batched",
            true,
            &[
                "gh api -X DELETE notifications/threads/1/subscription",
                "gh api -X DELETE notifications/threads/1",
            ][..],
        ),
        ("without_batches", false, &[][..]),
    ] {
        let fixture = if batched {
            Fixture::batched()
        } else {
            Fixture::new()
        };
        fixture.save_queued(&[(12, 30)]);
        fixture.request("acme/app", 12, &[requested(30, "sato")]);
        let thread = |id: u64, reason: &str, kind: &str, path: &str| {
            json!({
                "id": id.to_string(),
                "reason": reason,
                "subject": {
                    "type": kind,
                    "url": format!("https://api.github.com/repos/{path}"),
                },
            })
        };
        *fixture.inbox.lock().expect("set the inbox") = json!([
            thread(1, "review_requested", "PullRequest", "acme/app/pulls/12"),
            thread(2, "mention", "PullRequest", "acme/app/pulls/12"),
        ])
        .to_string();

        let polled = fixture.with_daemon(&Setup::default(), |daemon, _| {
            daemon.poll_once(&mut PrCache::new())
        });

        assert_eq!(polled, Ok(()), "case: {name}");
        assert_eq!(
            fixture.calls_starting("gh api -X DELETE"),
            expected,
            "case: {name}"
        );
    }
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("create a home");
        let config = ConfigFile::deserialize(json!({
            "repositories": {"acme/app": "~/src/app"},
            "choices": [{
                "id": "code",
                "label": "コードレビュー",
                "skill": "code-review",
                "prompt": "[${{.Skill}}]({{.SkillPath}}) {{.PR.URL}} {{.PR.HeadSHA}}",
            }],
        }))
        .expect("read the config")
        .resolve(home.path(), &home.path().join(".codex"))
        .expect("a valid config");
        let paths = ReviewPaths {
            config: home.path().join("review.json"),
            state: home.path().join("state"),
        };
        Self {
            home,
            paths,
            config,
            events: Mutex::new(BTreeMap::new()),
            answer: Mutex::new(String::new()),
            overrides: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
            opened: Mutex::new(Vec::new()),
            head: Mutex::new(HEAD.to_owned()),
            delivery: Mutex::new(Delivery::Sent),
            sent: Mutex::new(Vec::new()),
            creation: Mutex::new(Created::NotSent("no harnexus in the test".to_owned())),
            on_create: Mutex::new(None),
            started: Mutex::new(Vec::new()),
            inbox: Mutex::new("[]".to_owned()),
            live: Mutex::new(live("open", &["me"], &[])),
            live_of: Mutex::new(BTreeMap::new()),
        }
    }

    fn batched() -> Self {
        let mut fixture = Self::new();
        fixture.config.batches = Some(Batches {
            ready_at: vec![Time::constant(11, 0, 0, 0), Time::constant(16, 0, 0, 0)],
            lead: SignedDuration::from_mins(10),
        });
        fixture
    }

    // A daemon over the saved state, as after a restart.
    fn with_daemon<T>(
        &self,
        setup: &Setup<'_>,
        body: impl FnOnce(&Daemon<'_>, &StopRequest) -> T,
    ) -> T {
        let run = |call: &ToolCall<'_>| match setup.alerter {
            Some(alerter) if call.program == Path::new("alerter") => {
                self.note(call);
                alerter(call)
            }
            _ => self.run(call),
        };
        let send = |thread: &str, prompt: &str, _: &StopRequest| self.deliver(thread, prompt);
        let create = |chat: &NewChat<'_>, _: &StopRequest| self.create(chat);
        let tools = self.tools(&run, &send, &create);
        let stop = StopRequest::default();
        let real = |wait| pause(&stop, wait);
        let state = review_record::load_state(&self.paths)
            .expect("read the state")
            .unwrap_or_default();
        let zone = TimeZone::fixed(jiff::tz::offset(9));
        let log = |message: &str| {
            self.logs
                .lock()
                .expect("note the log")
                .push(message.to_owned());
        };
        let daemon = Daemon::new(
            DaemonDeps {
                tools: &tools,
                paths: &self.paths,
                log: &log,
                now: setup.now.unwrap_or(&Timestamp::now),
                zone: &zone,
                pause: match &setup.pause {
                    Pause::Immediate => &|_| true,
                    Pause::Real => &real,
                    Pause::With(pause) => *pause,
                },
                stop: &stop,
                replaced: None,
                run: "run-1",
            },
            state,
        );
        body(&daemon, &stop)
    }

    fn tools<'run>(
        &self,
        run: &'run RunTool<'run>,
        send: &'run SendToChat<'run>,
        create: &'run CreateChat<'run>,
    ) -> Tools<'run> {
        Tools {
            run,
            send,
            create,
            home: self.home.path().to_owned(),
            paths: self.paths.clone(),
            commands: Commands {
                gh: PathBuf::from("gh"),
                git: PathBuf::from("git"),
                alerter: PathBuf::from("alerter"),
                open: PathBuf::from("open"),
                osascript: PathBuf::from("osascript"),
                plutil: PathBuf::from("plutil"),
            },
            config: self.config.clone(),
        }
    }

    fn run(&self, call: &ToolCall<'_>) -> Result<Vec<u8>, String> {
        let line = self.note(call);
        let overridden = self
            .overrides
            .lock()
            .expect("read the overrides")
            .iter()
            .rev()
            .find(|(prefix, _)| line.starts_with(prefix))
            .map(|(_, answer)| Arc::clone(answer));
        if let Some(answer) = overridden {
            return answer(call);
        }
        let checkouts = self.home.path().join("src").display().to_string();
        if line == "gh api user" {
            return Ok(br#"{"login":"me"}"#.to_vec());
        }
        if line.starts_with("gh api --paginate -X GET search/issues") {
            return Ok(self.search().into_bytes());
        }
        if line.starts_with("gh api --paginate -X GET notifications") {
            return Ok(self
                .inbox
                .lock()
                .expect("read the inbox")
                .clone()
                .into_bytes());
        }
        if line.ends_with("/reviews?per_page=100") {
            return Ok(b"[]".to_vec());
        }
        if let Some(path) = line.strip_prefix("gh api --paginate ") {
            return self.events_of(path);
        }
        if let Some(path) = line.strip_prefix("gh api repos/") {
            let parts = path.split('/').collect::<Vec<_>>();
            let head = self.head.lock().expect("read the head").clone();
            let mut pull = serde_json::from_str::<serde_json::Value>(&pull_json(
                &format!("{}/{}", parts[0], parts[1]),
                parts[3],
                &head,
            ))
            .expect("a pull request");
            let requests_now = self
                .live_of
                .lock()
                .expect("read the live requests of the PR")
                .get(parts[3])
                .cloned()
                .unwrap_or_else(|| self.live.lock().expect("read the live requests").clone());
            for (field, value) in requests_now.as_object().expect("an object") {
                pull[field] = value.clone();
            }
            return Ok(pull.to_string().into_bytes());
        }
        if line.starts_with("alerter ") {
            return Ok(self
                .answer
                .lock()
                .expect("read the answer")
                .clone()
                .into_bytes());
        }
        if let Some(git) = line.strip_prefix(&format!("git -C {checkouts}/")) {
            // Each checkout under src is the clone of the acme repository of its name.
            let (name, command) = git.split_once(' ').expect("a git command");
            if command == "config --get remote.origin.url" {
                return Ok(format!("git@github.com:acme/{name}.git\n").into_bytes());
            }
            if command.starts_with("cat-file ") || command.starts_with("worktree add ") {
                return Ok(Vec::new());
            }
        }
        if let Some(link) = line.strip_prefix("open ") {
            self.opened
                .lock()
                .expect("note the link")
                .push(link.to_owned());
            return Ok(Vec::new());
        }
        if line.starts_with("osascript ") || line.starts_with("gh api -X DELETE ") {
            return Ok(Vec::new());
        }
        Err(format!("unexpected command: {line}"))
    }

    fn note(&self, call: &ToolCall<'_>) -> String {
        let line = iter::once(call.program.as_os_str())
            .chain(call.arguments.iter().map(OsString::as_os_str))
            .map(|part| part.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        self.calls.lock().expect("note the call").push(line.clone());
        line
    }

    // Each PR's updated_at follows its events, so a new event reads as an update.
    fn search(&self) -> String {
        let items = self
            .events
            .lock()
            .expect("read the events")
            .iter()
            .map(|(pr, events)| {
                let (repo, number) = pr.split_once('#').expect("repo#number");
                json!({
                    "number": number.parse::<u64>().expect("a number"),
                    "title": format!("PR {number}"),
                    "updated_at": events.len().to_string(),
                    "repository_url": format!("https://api.github.com/repos/{repo}"),
                })
            })
            .collect::<Vec<_>>();
        json!({"incomplete_results": false, "items": items}).to_string()
    }

    fn events_of(&self, path: &str) -> Result<Vec<u8>, String> {
        self.events
            .lock()
            .expect("read the events")
            .iter()
            .find(|(pr, _)| {
                let (repo, number) = pr.split_once('#').expect("repo#number");
                path.starts_with(&format!("repos/{repo}/issues/{number}/"))
            })
            .map(|(_, events)| events.clone().into_bytes())
            .ok_or_else(|| format!("no events for {path}"))
    }

    fn request(&self, repo: &str, number: u64, events: &[String]) {
        self.events.lock().expect("note the request").insert(
            format!("{repo}#{number}"),
            format!("[{}]", events.join(",")),
        );
    }

    fn answer(&self, answer: &str) {
        answer.clone_into(&mut self.answer.lock().expect("set the answer"));
    }

    fn answer_with(
        &self,
        prefix: &str,
        answer: impl Fn(&ToolCall<'_>) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    ) {
        self.overrides
            .lock()
            .expect("add the override")
            .push((prefix.to_owned(), Arc::new(answer)));
    }

    fn save_queued(&self, requests: &[(u64, u64)]) {
        let requests = requests
            .iter()
            .map(|&(number, event)| ("acme/app", number, event))
            .collect::<Vec<_>>();
        self.save_queued_in(&requests);
    }

    fn save_queued_in(&self, requests: &[(&str, u64, u64)]) {
        let now = Timestamp::now();
        let mut state = ReviewState::default();
        state.apply_poll(
            requests
                .iter()
                .map(|&(repo, number, event)| Found {
                    key: format!("{repo}#{number}@{event}"),
                    repo: repo.to_owned(),
                    number,
                    title: format!("PR {number}"),
                    requester: Some("tanaka".to_owned()),
                    team: None,
                })
                .collect(),
            now,
            false,
        );
        state.login = Some("me".to_owned());
        state.last_poll = Some(now);
        review_record::save_state(&self.paths, &state).expect("save the state");
    }

    // As the caller hands a selection over to this run, with its one write.
    fn select(&self, id: &str, keys: &[&str]) {
        let keys = keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
        let record = SelectionRecord {
            run: "run-1".to_owned(),
            ..SelectionRecord::of(&keys)
        };
        let created =
            review_record::create_selection(&self.paths, id, &record).expect("write the selection");
        assert!(created, "{id} was selected before");
    }

    fn selection(&self, id: &str) -> SelectionRecord {
        review_record::load_selection(&self.paths, id)
            .expect("read the selection")
            .expect("a recorded selection")
    }

    fn set_live(&self, live: serde_json::Value) {
        *self.live.lock().expect("set the live requests") = live;
    }

    fn set_live_of(&self, number: u64, live: serde_json::Value) {
        self.live_of
            .lock()
            .expect("set the live requests of the PR")
            .insert(number.to_string(), live);
    }

    // One pass of the batch thread on a Saturday, so no scheduled batch runs beside what was handed over.
    fn take_selections(&self) {
        let now = || tokyo("2026-11-21T12:00:00");
        self.with_daemon(
            &Setup {
                now: Some(&now),
                ..Setup::default()
            },
            |daemon, _| daemon.batch_once(),
        );
    }

    fn state(&self) -> ReviewState {
        review_record::load_state(&self.paths)
            .expect("read the state")
            .expect("a saved state")
    }

    fn status(&self, key: &str) -> Status {
        self.state()
            .requests
            .get(key)
            .unwrap_or_else(|| panic!("{key} is not in the state"))
            .status
    }

    fn wait_status(&self, key: &str, expected: Status) {
        wait_for(|| {
            review_record::load_state(&self.paths)
                .ok()
                .flatten()
                .and_then(|state| state.requests.get(key).map(|request| request.status))
                == Some(expected)
        });
    }

    fn ran(&self, prefix: &str) -> bool {
        self.calls
            .lock()
            .expect("read the calls")
            .iter()
            .any(|line| line.starts_with(prefix))
    }

    fn calls_starting(&self, prefix: &str) -> Vec<String> {
        self.calls
            .lock()
            .expect("read the calls")
            .iter()
            .filter(|line| line.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn count_calls(&self, text: &str) -> usize {
        self.calls
            .lock()
            .expect("read the calls")
            .iter()
            .filter(|line| line.contains(text))
            .count()
    }

    fn opened(&self) -> Vec<String> {
        self.opened.lock().expect("read the links").clone()
    }

    fn deliver(&self, thread: &str, prompt: &str) -> Delivery {
        self.sent
            .lock()
            .expect("note the send")
            .push((thread.to_owned(), prompt.to_owned()));
        self.delivery.lock().expect("read the delivery").clone()
    }

    fn sent(&self) -> Vec<(String, String)> {
        self.sent.lock().expect("read the sends").clone()
    }

    fn create(&self, chat: &NewChat<'_>) -> Created {
        self.started
            .lock()
            .expect("note the new chat")
            .push((chat.title.to_owned(), chat.prompt.to_owned()));
        if let Some(hook) = &*self.on_create.lock().expect("read the hook") {
            hook();
        }
        self.creation.lock().expect("read the creation").clone()
    }

    fn started(&self) -> Vec<(String, String)> {
        self.started.lock().expect("read the new chats").clone()
    }

    fn set_creation(&self, creation: Created) {
        *self.creation.lock().expect("set the creation") = creation;
    }

    fn link_chat(&self, repo: &str, number: u64, thread: &str) {
        review_record::record_chat(
            &self.paths,
            &ReviewChat {
                repo: repo.to_owned(),
                number,
                thread: thread.to_owned(),
                linked_at: "2026-11-13T00:00:00.000Z".to_owned(),
            },
        )
        .expect("link the chat");
    }

    fn set_head(&self, head: &str) {
        head.clone_into(&mut self.head.lock().expect("set the head"));
    }

    fn set_delivery(&self, delivery: Delivery) {
        *self.delivery.lock().expect("set the delivery") = delivery;
    }

    // The prompt of the code choice for PR 12 at `head`.
    fn prompt_at(&self, head: &str) -> String {
        let skill = self.home.path().join(".codex/skills/code-review/SKILL.md");
        format!(
            "[$code-review]({}) https://github.com/acme/app/pull/12 {head}",
            skill.display()
        )
    }

    fn worktree_at(&self, head: &str) -> PathBuf {
        self.home.path().join(format!(
            ".local/share/pr-wake/worktrees/acme/app/pr-12-{}",
            head.get(..12).unwrap_or_default()
        ))
    }

    fn worktree_prompt_at(&self, head: &str, key: &str) -> String {
        let prompt = with_worktree(
            &self.prompt_at(head),
            &self.worktree_at(head),
            &PullRequest {
                repo: "acme/app".to_owned(),
                number: 12,
                title: String::new(),
                url: String::new(),
                head_sha: head.to_owned(),
                base_ref: String::new(),
            },
        );
        with_request(&prompt, key)
    }

    // The title and the prompt of a new review chat for PR 12 at `head`.
    fn review_chat_at(&self, head: &str, key: &str) -> (String, String) {
        (
            "Review｜T PR#12".to_owned(),
            self.worktree_prompt_at(head, key),
        )
    }

    fn new_chat_at(&self, head: &str, key: &str) -> String {
        new_chat_link(
            &self.worktree_prompt_at(head, key),
            &self.home.path().join("review-home"),
        )
    }
}

// Runs the notify loop beside `body`, and stops it however `body` ends.
fn notifying<T>(daemon: &Daemon<'_>, stop: &StopRequest, body: impl FnOnce() -> T) -> T {
    struct StopOnDrop<'stop>(&'stop StopRequest);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.request();
        }
    }

    thread::scope(|scope| {
        let _stop = StopOnDrop(stop);
        scope.spawn(|| daemon.notify_loop(scope));
        body()
    })
}

fn wait_for(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "condition not reached");
        thread::sleep(Duration::from_millis(5));
    }
}

fn tokyo(local: &str) -> Timestamp {
    format!("{local}+09:00").parse().expect("parse the time")
}

fn requested(id: u64, requester: &str) -> String {
    json!({
        "id": id,
        "event": "review_requested",
        "review_requester": {"login": requester},
        "requested_reviewer": {"login": "me"},
    })
    .to_string()
}

fn group_of(call: &ToolCall<'_>) -> String {
    let arguments = call
        .arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let group = arguments
        .iter()
        .position(|argument| argument == "--group")
        .and_then(|index| arguments.get(index + 1))
        .expect("a --group argument");
    group.strip_prefix("pr-wake:").unwrap_or(group).to_owned()
}

fn live(state: &str, users: &[&str], teams: &[&str]) -> serde_json::Value {
    json!({
        "state": state,
        "requested_reviewers": users.iter().map(|login| json!({"login": login})).collect::<Vec<_>>(),
        "requested_teams": teams.iter().map(|slug| json!({"slug": slug})).collect::<Vec<_>>(),
    })
}

fn pull_json(repo: &str, number: &str, head: &str) -> String {
    json!({
        "number": number.parse::<u64>().expect("a number"),
        "title": "T",
        "html_url": format!("https://github.com/{repo}/pull/{number}"),
        "additions": 12,
        "deletions": 3,
        "changed_files": 2,
        "head": {"sha": head},
        "base": {"ref": "main", "repo": {"full_name": repo}},
    })
    .to_string()
}
