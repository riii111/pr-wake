mod daemon;
mod queue_table;
mod reply_hook;

use std::{
    cell::RefCell,
    env,
    io::{self, IsTerminal as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process, thread,
    time::{Duration, Instant},
};

use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use serde_json::Value;

use self::daemon::{Daemon, DaemonDeps};
use crate::{
    app::{
        review::{
            self, PullRequest,
            batch::NowRequest,
            config::{Choice, ConfiguredCommands, ReviewConfig},
            notice::{Notice, Selection, Size},
            one_line,
            request::request_queries,
            selection::{
                self, QueueEntry, SelectedOutcome, SelectionRecord, SelectionReport,
                is_selection_id,
            },
            state::{Found, ReviewState, Status},
            with_request, with_worktree,
        },
        time,
        watch::{
            SendOutcome,
            worker::{self, Workers as _},
        },
    },
    infra::{
        alerter,
        browser::Browser,
        codex_app::{new_chat_link, open_link},
        command::{RunTool, run_tool},
        gh::rest::GhRest,
        git::worktree::{Checkout, prepare_worktree},
        harnexus::{
            Bridge, CallTimeouts, CodexWorkers, Created, NewChat, call_socket_path, create_chat,
        },
        launchctl::agent_path,
        record::BaseDirectories,
        review_record::{self, ReviewChat, ReviewPaths},
        stop::StopRequest,
        watch_record::{self, WatchPaths},
    },
    runtime::{
        agent, output,
        termination::{self, ProgramWatch},
        watch,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewEnv {
    pub(crate) home: PathBuf,
    pub(crate) codex_home: PathBuf,
    // Names the per-user profile of nix-darwin, which holds commands launchd's PATH lacks.
    pub(crate) user: Option<String>,
    pub(crate) paths: ReviewPaths,
    // The watch's records, whose registered sender also sends to the review chats.
    pub(crate) watch_state: PathBuf,
}

// The commands the review runs, each an absolute path once resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Commands {
    gh: PathBuf,
    git: PathBuf,
    alerter: PathBuf,
    open: PathBuf,
    osascript: PathBuf,
    plutil: PathBuf,
}

struct Tools<'run> {
    run: &'run RunTool<'run>,
    send: &'run SendToChat<'run>,
    create: &'run CreateChat<'run>,
    // Where the default browser is read from.
    home: PathBuf,
    paths: ReviewPaths,
    commands: Commands,
    config: ReviewConfig,
}

type SendToChat<'send> = dyn Fn(&str, &str, &StopRequest) -> Delivery + Sync + 'send;

type CreateChat<'create> = dyn Fn(&NewChat<'_>, &StopRequest) -> Created + Sync + 'create;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Delivery {
    Sent,
    NotSent(String),
    // The chat may have it, so it is neither sent again nor replaced with a new chat.
    Unknown(String),
}

// `pr-wake review smoke`: one PR through the notification and the launch, as a request would go.
pub(crate) struct Smoke<'smoke> {
    pub(crate) config: &'smoke Path,
    pub(crate) pr: &'smoke str,
    pub(crate) requester: Option<&'smoke str>,
    pub(crate) no_open: bool,
}

// What a launch got to before it ended, which the state keeps either way.
struct Launched {
    head: Option<String>,
    worktree: Option<PathBuf>,
    outcome: SelectedOutcome,
    review_started: bool,
}

// Well under the one second within which a wait must notice a stop request.
const STOP_CHECK: Duration = Duration::from_millis(500);
const STATUS_ROWS: usize = 20;
// A selection's caller checks this often for 5 minutes, and a selection still running then is left to `review outcome`.
const SELECTION_CHECK: Duration = Duration::from_millis(500);
const SELECTION_WAITS: u32 = 600;

// Runs until a stop request, or until the program is replaced so that launchd starts the new one.
pub(crate) fn run(config: &Path, env: &ReviewEnv) -> Result<(), String> {
    let stop = StopRequest::default();
    termination::install(stop.clone())
        .map_err(|error| format!("cannot handle termination signals: {error}"))?;

    let send = harnexus_sender(env);
    let create = harnexus_creator(env);
    let tools = load_tools(config, env, &run_tool, &send, &create)?;
    let _lock = match review_record::hold_lock(&env.paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Err(format!(
                "another pr-wake review is running ({})",
                env.paths.state.display()
            ));
        }
        Err(error) => return Err(error.to_string()),
    };
    let state = review_record::load_state(&env.paths)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    let run = format!("{}-{}", Timestamp::now().as_nanosecond(), process::id());
    review_record::record_run(&env.paths, &run).map_err(|error| error.to_string())?;

    let program = env::current_exe().ok().and_then(ProgramWatch::new);
    if program.is_none() {
        log_line("cannot inspect the program, so a reinstall is not noticed");
    }
    log_line(&format!(
        "watching every {}s with {} choices",
        tools.config.poll_interval_seconds,
        tools.config.choices.len()
    ));

    let replaced = program
        .as_ref()
        .map(|program| move || program.is_replaced());
    let wait = |duration| pause(&stop, duration);
    let zone = TimeZone::system();
    let ended = Daemon::new(
        DaemonDeps {
            tools: &tools,
            paths: &env.paths,
            log: &log_line,
            now: &Timestamp::now,
            zone: &zone,
            pause: &wait,
            stop: &stop,
            replaced: replaced
                .as_ref()
                .map(|replaced| replaced as &(dyn Fn() -> bool + Sync)),
            run: &run,
        },
        state,
    )
    .run();
    log_line("stopped");
    ended
}

// Read from the state alone.
pub(crate) fn status(paths: &ReviewPaths, zone: &TimeZone) -> Result<String, String> {
    let state = review_record::load_state(paths).map_err(|error| error.to_string())?;
    Ok(state.map_or_else(
        || format!("no state yet: {}\n", paths.state_file().display()),
        |state| status_text(&state, zone),
    ))
}

// Each line of the report goes to `out` as it is known, so a later failure keeps what was found.
pub(crate) fn check(
    config: &Path,
    env: &ReviewEnv,
    run: &RunTool<'_>,
    stop: &StopRequest,
    out: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let send = harnexus_sender(env);
    let create = harnexus_creator(env);
    let tools = load_tools(config, env, run, &send, &create)?;
    let commands = &tools.commands;
    out(&format!("config: {}", config.display()));
    out(&format!(
        "commands: gh={} git={} alerter={} open={} osascript={}",
        commands.gh.display(),
        commands.git.display(),
        commands.alerter.display(),
        commands.open.display(),
        commands.osascript.display()
    ));
    out(&format!(
        "pollIntervalSeconds: {}",
        tools.config.poll_interval_seconds
    ));
    out(&format!(
        "worktreeRoot: {}",
        tools.config.worktree_root.display()
    ));
    for (repo, checkout) in &tools.config.repositories {
        out(&format!("repository: {repo} -> {}", checkout.display()));
    }
    for choice in &tools.config.choices {
        out(&format!(
            "choice: {} {:?} -> {}",
            choice.id,
            choice.label,
            choice.skill_path.display()
        ));
    }

    let github = github(&tools, stop);
    out(&format!("github login: {}", github.current_login()?));
    for query in request_queries(&tools.config.owners(), &tools.config.teams) {
        let hits = github.search_pull_requests(&query)?;
        out(&format!("pending ({query}): {}", hits.len()));
        if let Some(first) = hits.first() {
            github
                .review_requests(&first.repo, first.number)
                .map_err(|error| {
                    format!("issue events of {}#{}: {error}", first.repo, first.number)
                })?;
        }
    }
    Ok(())
}

pub(crate) fn smoke(
    smoke: &Smoke<'_>,
    env: &ReviewEnv,
    run: &RunTool<'_>,
    stop: &StopRequest,
    out: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let (repo, number) = review::parse_pr_ref(smoke.pr)?;
    let send = harnexus_sender(env);
    let create = harnexus_creator(env);
    let tools = load_tools(smoke.config, env, run, &send, &create)?;
    let pull = github(&tools, stop).pull_request(&repo, number)?;
    let pr = pull.pr;
    out(&format!(
        "pr: {}#{} {} head={}",
        pr.repo, pr.number, pr.title, pr.head_sha
    ));

    let request = Found {
        key: format!("smoke:{}#{}", pr.repo, pr.number),
        repo: pr.repo.clone(),
        number: pr.number,
        title: pr.title.clone(),
        requester: smoke.requester.map(str::to_owned),
        team: None,
    };
    let selection = ask_owner(&tools, &request, Some(&pull.size), stop, &mut |line| {
        out(line);
    })?;
    out(&format!("selection: {}", selection.name()));
    let Selection::Chosen(index) = selection else {
        return Ok(());
    };
    let choice = tools
        .config
        .choices
        .get(index)
        .ok_or_else(|| format!("no choice {index} in the config"))?;
    out(&format!("choice: {} ({})", choice.id, choice.skill));

    if smoke.no_open {
        let prompt = choice.render(&pr, smoke.requester);
        out(&format!("prompt: {prompt}"));
        let worktree = prepare(&tools, &pr, stop)?;
        let opened = with_request(&with_worktree(&prompt, &worktree, &pr), &request.key);
        out(&format!("worktree: {}", worktree.display()));
        match linked_chat(&tools, &pr)? {
            Some(chat) => {
                out(&format!("chat: {}", chat.thread));
                out(&format!("sent prompt: {opened}"));
            }
            None => out(&format!(
                "link when no chat can be started: {}",
                new_chat_link(&opened, &tools.config.chat_home)
            )),
        }
        return Ok(());
    }
    // Read again after the choice, so the review is pinned to the head at the time the owner chose.
    let pr = github(&tools, stop).pull_request(&repo, number)?.pr;
    let launched = launch(&tools, choice, &request, &pr, stop);
    if let Some(worktree) = &launched.worktree {
        out(&format!("worktree: {}", worktree.display()));
    }
    match launched.outcome {
        SelectedOutcome::Started { thread } => {
            out(&format!("started: the review runs in chat {thread}"));
        }
        SelectedOutcome::SentToLinked { thread } => {
            out(&format!(
                "sent: the review went to the linked chat {thread}"
            ));
        }
        SelectedOutcome::Opened { reason } => out(&format!(
            "opened: send the prompt in the new Codex chat to start the review ({})",
            reason.unwrap_or_default()
        )),
        SelectedOutcome::Failed { error, .. } => return Err(error),
        SelectedOutcome::Reported { .. }
        | SelectedOutcome::NotQueued { .. }
        | SelectedOutcome::Stopped
        | SelectedOutcome::Unconfirmed => {}
    }
    Ok(())
}

pub(crate) fn install(env: &ReviewEnv) -> Result<(), String> {
    let config = &env.paths.config;
    if !config.exists() {
        return Err(format!(
            "{} not found; copy config.example.json from the pr-wake repository and edit it",
            config.display()
        ));
    }
    // The config is checked before the running agent stops, so a bad config leaves it running.
    check_from_terminal(config, env)?;
    let hook = reply_hook::install(
        &env.home.join("review-home"),
        &agent::program()?,
        &env.watch_state,
    )?;
    print_line(&format!(
        "Review the reply hook in Codex Settings > Hooks: {}",
        hook.display()
    ));
    agent::install(agent::REVIEW, &env.home, env.user.as_deref(), &|name| {
        env::var_os(name)
    })
}

pub(crate) fn check_reply(watch_state: &Path) -> Result<(), String> {
    let event = serde_json::from_reader(io::stdin().lock()).map_err(|error| error.to_string())?;
    if let Some(denial) = reply_hook::denial(&event, watch_state)? {
        print_line(&denial.to_string());
    }
    Ok(())
}

// Run in the review chat, which `CODEX_THREAD_ID` names.
pub(crate) fn link(
    env: &ReviewEnv,
    run: &RunTool<'_>,
    stop: &StopRequest,
    pr: &str,
    caller: Result<String, String>,
    now: Timestamp,
) -> Result<String, String> {
    let (repo, number) = review::parse_pr_ref(pr)?;
    // Decided before the caller is read, so an independent review of one's own PR ends normally from any chat.
    let config = review_record::read_config(&env.paths.config, &env.home, &env.codex_home)?;
    let gh = match config.commands.gh {
        Some(gh) => gh,
        None => find_command("gh", &agent_path(&env.home, env.user.as_deref()))?,
    };
    let github = GhRest { run, gh: &gh, stop };
    if is_own_pull_request(&github, &repo, number)? {
        return Ok(format!(
            "skipped {repo}#{number}: it is your own pull request, so no re-request comes to this chat"
        ));
    }
    let thread = caller?;
    if worker::is_t3_worker(&thread) {
        return Err(
            "pr-wake review link is for the Codex App chat the review opened, not a T3 Code thread"
                .to_owned(),
        );
    }
    review_record::record_chat(
        &env.paths,
        &ReviewChat {
            repo: repo.clone(),
            number,
            thread: thread.clone(),
            linked_at: time::format_timestamp(now),
        },
    )
    .map_err(|error| error.to_string())?;
    Ok(format!(
        "linked {repo}#{number} to chat {thread}; its re-requests are sent here"
    ))
}

pub(crate) fn request_now(
    env: &ReviewEnv,
    pr: Option<&str>,
    at: Timestamp,
) -> Result<String, String> {
    ensure_review_running(&env.paths)?;
    let config = review_record::read_config(&env.paths.config, &env.home, &env.codex_home)?;
    if config.batches.is_none() {
        return Err(format!(
            "pr-wake review now needs batches in {}",
            env.paths.config.display()
        ));
    }
    let pr = pr.map(|pr| startable_pr(&env.paths, pr)).transpose()?;
    // The running review holds the state's lock, so the request goes to it through a file of its own.
    review_record::request_now(&env.paths, &NowRequest { pr: pr.clone() }, at)
        .map_err(|error| error.to_string())?;
    Ok(pr.map_or_else(
        || "saved a request to start the queued reviews".to_owned(),
        |pr| format!("saved a request to start a review of {pr}"),
    ))
}

pub(crate) fn queue(paths: &ReviewPaths) -> Result<Vec<QueueEntry>, String> {
    // An empty queue would hide a review that has never saved a state, so that is an error.
    let state = review_record::load_state(paths)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "no state yet: {}; is pr-wake review running?",
                paths.state_file().display()
            )
        })?;
    // Before a poll succeeds the queue is unread rather than empty, so its error or the wait is reported instead.
    if state.last_poll.is_none() {
        return Err(state.last_error.map_or_else(
            || "the review has not polled GitHub yet; try again after its first poll".to_owned(),
            |error| format!("the review could not poll GitHub yet: {error}"),
        ));
    }
    let mut entries = selection::queue(&state);
    for entry in &mut entries {
        // An unreadable chat record should still let the queued request be listed.
        entry.review_thread = review_record::load_chat(paths, &entry.repo, entry.number)
            .ok()
            .flatten()
            .map(|chat| chat.thread);
    }
    Ok(entries)
}

// Hands the chosen requests to the running review under the caller's id and waits for what it did with them, up to `waits` checks.
pub(crate) fn select(
    env: &ReviewEnv,
    id: &str,
    keys: &[String],
    pause: &dyn Fn(Duration) -> bool,
    waits: u32,
) -> Result<SelectionReport, String> {
    if !is_selection_id(id) {
        return Err(format!("not a selection id: {id}"));
    }
    // A repeated id reads what its first submission became, so a lost answer never starts a second review.
    let recorded =
        review_record::load_selection(&env.paths, id).map_err(|error| error.to_string())?;
    if recorded.is_some() {
        return await_selection(&env.paths, id, pause, waits);
    }
    let config = review_record::read_config(&env.paths.config, &env.home, &env.codex_home)?;
    if config.batches.is_none() {
        return Err(format!(
            "pr-wake review select needs batches in {}",
            env.paths.config.display()
        ));
    }
    ensure_review_running(&env.paths)?;
    let run = review_record::load_run(&env.paths)
        .map_err(|error| error.to_string())?
        .ok_or("the running review has not recorded its run; restart it with `pr-wake review stop` and `pr-wake review start`")?;
    // The record appears whole or not at all and is never replaced here, so it is the one handoff whichever caller of the id wins.
    let record = SelectionRecord {
        run,
        ..SelectionRecord::of(keys)
    };
    review_record::create_selection(&env.paths, id, &record).map_err(|error| error.to_string())?;
    await_selection(&env.paths, id, pause, waits)
}

fn ensure_review_running(paths: &ReviewPaths) -> Result<(), String> {
    // A request left while the review is stopped would start on its next run, long after the owner chose.
    match review_record::hold_shared_lock(paths) {
        Ok(Some(_lock)) => {
            Err("pr-wake review is not running; start it with `pr-wake review start`".to_owned())
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn selection_outcome(
    env: &ReviewEnv,
    id: &str,
    pause: &dyn Fn(Duration) -> bool,
    waits: u32,
) -> Result<SelectionReport, String> {
    if !is_selection_id(id) {
        return Err(format!("not a selection id: {id}"));
    }
    await_selection(&env.paths, id, pause, waits)
}

pub(crate) fn queue_from_terminal(env: &ReviewEnv, json: bool, plain: bool) -> Result<(), String> {
    let entries = queue(&env.paths)?;
    if json {
        print_json(&serde_json::json!({ "requests": entries }))
    } else if plain
        || (io::stdout().is_terminal() && env::var_os("TERM").is_some_and(|term| term == "dumb"))
    {
        output::write_stdout(&queue_table::plain_links(&entries));
        Ok(())
    } else if io::stdout().is_terminal() {
        let width =
            terminal_size::terminal_size_of(io::stdout()).map_or(80, |(w, _)| usize::from(w.0));
        output::write_stdout(&queue_table::render(
            &entries,
            width,
            env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
            env::var("COLORFGBG").ok().as_deref().and_then(|colors| {
                match colors.rsplit(';').next()? {
                    "0" | "8" => Some("\x1b[48;5;235m"),
                    "7" | "15" => Some("\x1b[48;5;254m"),
                    _ => None,
                }
            }),
        ));
        Ok(())
    } else {
        output::write_stdout(&selection::queue_lines(&entries));
        Ok(())
    }
}

pub(crate) fn select_from_skill(env: &ReviewEnv, id: &str, keys: &[String]) -> Result<(), String> {
    let stop = stop_on_termination()?;
    let report = select(env, id, keys, &|wait| pause(&stop, wait), SELECTION_WAITS)?;
    print_json(&report)
}

pub(crate) fn selection_outcome_from_skill(env: &ReviewEnv, id: &str) -> Result<(), String> {
    let stop = stop_on_termination()?;
    let report = selection_outcome(env, id, &|wait| pause(&stop, wait), SELECTION_WAITS)?;
    print_json(&report)
}

pub(crate) fn request_now_from_terminal(env: &ReviewEnv, pr: Option<&str>) -> Result<(), String> {
    print_line(&request_now(env, pr, Timestamp::now())?);
    Ok(())
}

pub(crate) fn link_from_chat(env: &ReviewEnv, pr: &str) -> Result<(), String> {
    let caller = watch::caller_id(&|name| env::var_os(name)).map_err(|failure| failure.to_string());
    let stop = stop_on_termination()?;
    print_line(&link(env, &run_tool, &stop, pr, caller, Timestamp::now())?);
    Ok(())
}

pub(crate) fn show_status(env: &ReviewEnv) -> Result<(), String> {
    agent::print_loaded(agent::REVIEW);
    output::write_stdout(&status(&env.paths, &TimeZone::system())?);
    Ok(())
}

pub(crate) fn check_from_terminal(config: &Path, env: &ReviewEnv) -> Result<(), String> {
    let stop = stop_on_termination()?;
    check(config, env, &run_tool, &stop, &mut print_line)
}

pub(crate) fn smoke_from_terminal(trial: &Smoke<'_>, env: &ReviewEnv) -> Result<(), String> {
    let stop = stop_on_termination()?;
    smoke(trial, env, &run_tool, &stop, &mut print_line)
}

impl ReviewEnv {
    #[must_use]
    pub(crate) fn from_process() -> Option<Self> {
        let home = env::home_dir()?;
        let codex_home = env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".codex"));
        let user = agent::user();
        let directories = BaseDirectories::from_environment()?;
        Some(Self {
            home,
            codex_home,
            user,
            paths: ReviewPaths::of(&directories),
            watch_state: WatchPaths::of(&directories).state,
        })
    }
}

fn load_tools<'run>(
    config: &Path,
    env: &ReviewEnv,
    run: &'run RunTool<'run>,
    send: &'run SendToChat<'run>,
    create: &'run CreateChat<'run>,
) -> Result<Tools<'run>, String> {
    let config = review_record::load_config(config, &env.home, &env.codex_home)?;
    let commands = resolve_commands(
        &config.commands,
        &agent_path(&env.home, env.user.as_deref()),
    )?;
    Ok(Tools {
        run,
        send,
        create,
        home: env.home.clone(),
        paths: env.paths.clone(),
        commands,
        config,
    })
}

fn harnexus_sender(env: &ReviewEnv) -> impl Fn(&str, &str, &StopRequest) -> Delivery + Sync {
    |thread, prompt, stop| match harnexus_bridge(env, thread, stop) {
        Ok((bridge, sender)) => send_to_chat(&bridge, &sender, thread, prompt),
        Err(reason) => Delivery::NotSent(reason),
    }
}

fn harnexus_creator(env: &ReviewEnv) -> impl Fn(&NewChat<'_>, &StopRequest) -> Created + Sync {
    |chat, stop| match harnexus_bridge(env, "", stop) {
        Ok((bridge, sender)) => create_chat(
            &mut |tool, arguments| bridge.call(&sender, tool, &arguments),
            chat,
        ),
        Err(reason) => Created::NotSent(reason),
    }
}

// The bridge to harnexus and the chat to call it as, which is never `thread` itself.
fn harnexus_bridge(
    env: &ReviewEnv,
    thread: &str,
    stop: &StopRequest,
) -> Result<(Bridge, String), String> {
    let registered = watch_record::load_sender(&env.watch_state).map_err(|error| error.to_string());
    // Sent from the chat registered for the watch, as a chat cannot message itself.
    let sender = worker::sender_for(registered, thread)?;
    let socket = call_socket_path(
        env::var_os("HARNEXUS_CALL_SOCKET").as_deref(),
        env::var_os("HARNEXUS_STATE_PATH").as_deref(),
        Some(&env.home),
    );
    Ok((
        Bridge::new(socket, CallTimeouts::STANDARD, stop.clone()),
        sender,
    ))
}

fn send_to_chat(bridge: &Bridge, sender: &str, thread: &str, prompt: &str) -> Delivery {
    let message = RefCell::new(String::new());
    let mut codex = CodexWorkers::new(
        Box::new(|caller, tool, arguments| {
            let answer = bridge.call(caller, tool, &arguments);
            answer
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .clone_into(&mut message.borrow_mut());
            answer
        }),
        Box::new(|| Ok(None)),
    );
    let sent = codex.send(sender, thread, prompt);
    let reason = format!("{}: {}", sent.reported, message.borrow());
    match sent.outcome {
        SendOutcome::Done => Delivery::Sent,
        SendOutcome::NotSent => Delivery::NotSent(reason),
        SendOutcome::Unknown(_) => Delivery::Unknown(reason),
    }
}

fn ask_owner(
    tools: &Tools<'_>,
    request: &Found,
    size: Option<&Size>,
    close: &StopRequest,
    log: &mut dyn FnMut(&str),
) -> Result<Selection, String> {
    let notice = Notice::of(request, &tools.config.choices, size);
    let browser = Browser {
        run: tools.run,
        open: &tools.commands.open,
        plutil: &tools.commands.plutil,
        home: &tools.home,
    };
    loop {
        let selection = alerter::notify(
            tools.run,
            &tools.commands.alerter,
            &notice,
            tools.config.notification_timeout_seconds,
            close,
        )?;
        if selection != Selection::Opened || close.is_requested() {
            return Ok(selection);
        }
        let url = format!(
            "https://github.com/{}/pull/{}",
            request.repo, request.number
        );
        if let Err(error) = browser.open_in_new_window(&url, close) {
            log(&format!("open {url}: {error}"));
        }
    }
}

fn launch(
    tools: &Tools<'_>,
    choice: &Choice,
    request: &Found,
    pr: &PullRequest,
    stop: &StopRequest,
) -> Launched {
    let ended = |worktree, outcome, review_started| Launched {
        head: Some(pr.head_sha.clone()),
        worktree,
        outcome,
        review_started,
    };
    let failed = |worktree, error| {
        ended(
            worktree,
            SelectedOutcome::Failed {
                error,
                thread: None,
            },
            false,
        )
    };
    let linked = match linked_chat(tools, pr) {
        Ok(linked) => linked,
        Err(error) => return failed(None, error),
    };
    let worktree = match prepare(tools, pr, stop) {
        Ok(worktree) => worktree,
        Err(error) => return failed(None, error),
    };
    let prompt = with_request(
        &with_worktree(
            &choice.render(pr, request.requester.as_deref()),
            &worktree,
            pr,
        ),
        &request.key,
    );

    // A linked PR stays in its chat, so a failed send is reported rather than split off into a new chat.
    if let Some(chat) = linked {
        let thread = chat.thread;
        let error = match (tools.send)(&thread, &prompt, stop) {
            Delivery::Sent => {
                return ended(
                    Some(worktree),
                    SelectedOutcome::SentToLinked { thread },
                    true,
                );
            }
            Delivery::NotSent(reason) => format!("could not send to chat {thread}: {reason}"),
            Delivery::Unknown(reason) => format!(
                "the send to chat {thread} could not be confirmed; check that chat before asking it again: {reason}"
            ),
        };
        return ended(
            Some(worktree),
            SelectedOutcome::Failed {
                error,
                thread: Some(thread),
            },
            false,
        );
    }

    let title = format!("Review｜{} PR#{}", one_line(&pr.title), pr.number);
    let created = (tools.create)(
        &NewChat {
            project: &tools.config.chat_home,
            title: &title,
            prompt: &prompt,
        },
        stop,
    );
    let unstarted = match created {
        // A confirmed new chat has begun even if its link fails afterwards, so it keeps an older request from a second chat.
        Created::Started(thread) => {
            let outcome = match link_started(tools, pr, &thread) {
                Ok(()) => SelectedOutcome::Started { thread },
                Err(error) => SelectedOutcome::Failed {
                    error,
                    thread: Some(thread),
                },
            };
            return ended(Some(worktree), outcome, true);
        }
        // Opening another chat could leave two reviews of one request.
        Created::Unknown(reason) => {
            return failed(
                Some(worktree),
                format!(
                    "the new review chat could not be confirmed; check Codex App before choosing again: {reason}"
                ),
            );
        }
        Created::NotSent(reason) => reason,
    };
    let link = new_chat_link(&prompt, &tools.config.chat_home);
    match open_link(tools.run, &tools.commands.open, &link, stop) {
        Ok(()) => ended(
            Some(worktree),
            SelectedOutcome::Opened {
                reason: Some(unstarted),
            },
            false,
        ),
        Err(error) => failed(Some(worktree), format!("open deep link: {error}")),
    }
}

fn link_started(tools: &Tools<'_>, pr: &PullRequest, thread: &str) -> Result<(), String> {
    review_record::record_chat(
        &tools.paths,
        &ReviewChat {
            repo: pr.repo.clone(),
            number: pr.number,
            thread: thread.to_owned(),
            linked_at: time::format_timestamp(Timestamp::now()),
        },
    )
    .map_err(|error| {
        format!("the review started in chat {thread}, but its re-requests cannot be linked to it: {error}")
    })
}

fn startable_pr(paths: &ReviewPaths, pr: &str) -> Result<String, String> {
    let (repo, number) = review::parse_pr_ref(pr)?;
    let state = review_record::load_state(paths)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    // Checked here, as the running review could only log a PR it has no request for.
    if state.startable(&repo, number).is_none() {
        return Err(format!(
            "{repo}#{number} has no queued or reported review request"
        ));
    }
    Ok(format!("{repo}#{number}"))
}

fn await_selection(
    paths: &ReviewPaths,
    id: &str,
    pause: &dyn Fn(Duration) -> bool,
    waits: u32,
) -> Result<SelectionReport, String> {
    let mut wait = 0;
    let record = loop {
        let record = review_record::load_selection(paths, id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!("no selection {id}; it was never submitted or is past its retention")
            })?;
        if record.complete || wait == waits || !pause(SELECTION_CHECK) {
            break record;
        }
        wait += 1;
    };
    let state = review_record::load_state(paths)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    // Kept after it is read, so an answer lost on the way is read again; the review removes old ones as it starts.
    Ok(selection::report(id, &record, &state))
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    let line = serde_json::to_string(value).map_err(|error| error.to_string())?;
    print_line(&line);
    Ok(())
}

fn is_own_pull_request(github: &GhRest<'_>, repo: &str, number: u64) -> Result<bool, String> {
    // gh may have switched accounts since the review saved its login, so the login is asked of GitHub every time.
    let login = github.current_login()?;
    let author = github.pull_request(repo, number)?.author;
    Ok(author.is_some_and(|author| author.eq_ignore_ascii_case(&login)))
}

fn linked_chat(tools: &Tools<'_>, pr: &PullRequest) -> Result<Option<ReviewChat>, String> {
    review_record::load_chat(&tools.paths, &pr.repo, pr.number)
        .map_err(|error| format!("read the linked review chat: {error}"))
}

fn prepare(tools: &Tools<'_>, pr: &PullRequest, stop: &StopRequest) -> Result<PathBuf, String> {
    let checkout = tools.config.checkout_of(&pr.repo).ok_or_else(|| {
        format!(
            "{} has no local checkout in repositories of the config",
            pr.repo
        )
    })?;
    prepare_worktree(
        &Checkout {
            run: tools.run,
            git: &tools.commands.git,
            path: &checkout,
            stop,
        },
        &review::worktree_path(&tools.config.worktree_root, pr),
        pr,
    )
}

fn github<'tools>(tools: &'tools Tools<'_>, stop: &'tools StopRequest) -> GhRest<'tools> {
    GhRest {
        run: tools.run,
        gh: &tools.commands.gh,
        stop,
    }
}

fn status_text(state: &ReviewState, zone: &TimeZone) -> String {
    let local = |at: Timestamp, format: &str| {
        at.to_zoned_datetime(zone.clone())
            .strftime(format)
            .to_string()
    };
    let mut lines = vec![
        format!("login: {}", state.login.as_deref().unwrap_or_default()),
        format!(
            "last poll: {}",
            state
                .last_poll
                .map_or_else(|| "never".to_owned(), |at| local(at, "%Y-%m-%d %H:%M:%S"))
        ),
    ];
    if let Some(error) = &state.last_error {
        lines.push(format!("last error: {error}"));
    }

    let mut requests = state
        .requests
        .values()
        .filter(|request| request.status != Status::Baseline)
        .collect::<Vec<_>>();
    requests.sort_by(|left, right| {
        (right.updated_at, &left.found.key).cmp(&(left.updated_at, &right.found.key))
    });
    for request in requests.iter().take(STATUS_ROWS) {
        let mut line = format!(
            "{}  {:<9} {}#{} {}",
            local(request.updated_at, "%m-%d %H:%M"),
            request.status.name(),
            request.found.repo,
            request.found.number,
            one_line(&request.found.title)
        );
        if let Some(choice) = &request.choice {
            line.push_str("  [");
            line.push_str(choice);
            line.push(']');
        }
        if let Some(error) = &request.error {
            line.push_str("  error: ");
            line.push_str(error);
        }
        lines.push(line);
    }
    if requests.len() > STATUS_ROWS {
        lines.push(format!("... {} more", requests.len() - STATUS_ROWS));
    }

    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn resolve_commands(
    configured: &ConfiguredCommands,
    directories: &[PathBuf],
) -> Result<Commands, String> {
    let resolve = |name: &str, configured: &Option<PathBuf>| {
        configured
            .clone()
            .map_or_else(|| find_command(name, directories), Ok)
    };
    Ok(Commands {
        gh: resolve("gh", &configured.gh)?,
        git: resolve("git", &configured.git)?,
        alerter: resolve("alerter", &configured.alerter)?,
        open: resolve("open", &configured.open)?,
        osascript: resolve("osascript", &configured.osascript)?,
        // Without it the default browser is unknown, so the PR opens as `open` does.
        plutil: find_command("plutil", directories)
            .unwrap_or_else(|_| PathBuf::from("/usr/bin/plutil")),
    })
}

fn find_command(name: &str, directories: &[PathBuf]) -> Result<PathBuf, String> {
    directories
        .iter()
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| {
            let searched = directories
                .iter()
                .map(|directory| directory.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{name} not found in {searched}; set commands.{name} in the config")
        })
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

fn stop_on_termination() -> Result<StopRequest, String> {
    let stop = StopRequest::default();
    // Ctrl-C in the terminal stops what the command waits on, so no notification is left on screen.
    termination::install(stop.clone())
        .map_err(|error| format!("cannot handle termination signals: {error}"))?;
    Ok(stop)
}

fn print_line(line: &str) {
    output::write_stdout(&format!("{line}\n"));
}

fn log_line(message: &str) {
    let at = ZonedDateTime::now()
        .strftime("%Y/%m/%d %H:%M:%S")
        .to_string();
    // launchd sends the agent's standard error to its log.
    output::write_stderr(&format!("{at} {message}\n"));
}

fn pause(stop: &StopRequest, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    while !stop.is_requested() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(STOP_CHECK));
    }
    false
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        fs, iter,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;
    use crate::{
        app::watch::pr::{PrLink, PrRef},
        infra::command::ToolCall,
    };

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    // A home with a review config whose commands are fakes answered by `answer`.
    struct ReviewHome {
        directory: tempfile::TempDir,
        env: ReviewEnv,
        author: Mutex<String>,
        calls: Mutex<Vec<String>>,
    }

    #[test]
    fn configured_command_wins_and_others_are_found_in_order() {
        let directory = tempfile::tempdir().expect("create a directory");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        for (folder, name, mode) in [
            (&first, "git", 0o644),
            (&second, "git", 0o755),
            (&first, "alerter", 0o755),
            (&second, "alerter", 0o755),
            (&second, "open", 0o755),
            (&second, "osascript", 0o755),
        ] {
            write_program(&folder.join(name), mode);
        }
        let configured = ConfiguredCommands {
            gh: Some(PathBuf::from("/opt/gh")),
            ..ConfiguredCommands::default()
        };

        let commands = resolve_commands(&configured, &[first.clone(), second.clone()]);

        assert_eq!(
            commands,
            Ok(Commands {
                gh: PathBuf::from("/opt/gh"),
                git: second.join("git"),
                alerter: first.join("alerter"),
                open: second.join("open"),
                osascript: second.join("osascript"),
                plutil: PathBuf::from("/usr/bin/plutil"),
            })
        );
    }

    #[test]
    fn status_lists_the_latest_requests_without_the_baseline() {
        let mut state = ReviewState::default();
        let at = |text: &str| text.parse::<Timestamp>().expect("parse the time");
        state.apply_poll(vec![found(1)], at("2026-11-12T00:00:00Z"), true);
        state.apply_poll(
            vec![found(1), found(2), found(3), found(4)],
            at("2026-11-12T01:00:00Z"),
            false,
        );
        let launched = state.requests.get_mut("acme/app#2@2").expect("request");
        launched.status = Status::Launched;
        launched.choice = Some("code".to_owned());
        launched.updated_at = at("2026-11-12T02:30:00Z");
        let failed = state.requests.get_mut("acme/app#3@3").expect("request");
        failed.status = Status::Failed;
        failed.error = Some("no checkout".to_owned());
        state
            .requests
            .get_mut("acme/app#4@4")
            .expect("request")
            .status = Status::Reported;
        state.login = Some("me".to_owned());
        state.last_poll = Some(at("2026-11-12T02:31:05Z"));

        let text = status_text(&state, &TimeZone::fixed(jiff::tz::offset(9)));

        assert_eq!(
            text,
            "login: me\nlast poll: 2026-11-12 11:31:05\n11-12 11:30  launched  acme/app#2 PR 2  [code]\n11-12 10:00  failed    acme/app#3 PR 3  error: no checkout\n11-12 10:00  reported  acme/app#4 PR 4\n"
        );
    }

    #[test]
    fn pause_ends_early_on_a_stop_request() {
        let stop = StopRequest::default();
        let started = Instant::now();

        let (completed, stopped) = thread::scope(|scope| {
            let waiter = scope.spawn(|| pause(&stop, Duration::from_secs(60)));
            thread::sleep(Duration::from_millis(50));
            stop.request();
            (
                pause(&StopRequest::default(), Duration::ZERO),
                waiter.join().expect("join"),
            )
        });

        assert!(completed);
        assert!(!stopped);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn check_reports_the_config_and_what_is_pending() {
        let home = ReviewHome::new();
        let mut lines = Vec::new();

        let checked = check(
            &home.env.paths.config,
            &home.env,
            &|call| home.answer(call, "[]"),
            &StopRequest::default(),
            &mut |line| lines.push(line.to_owned()),
        );

        assert_eq!(checked, Ok(()));
        let checkout = home.directory.path().join("src/app");
        let skill = home
            .directory
            .path()
            .join(".codex/skills/code-review/SKILL.md");
        assert_eq!(
            lines,
            [
                format!("config: {}", home.env.paths.config.display()),
                "commands: gh=/x/gh git=/x/git alerter=/x/alerter open=/x/open osascript=/x/osascript".to_owned(),
                "pollIntervalSeconds: 30".to_owned(),
                format!(
                    "worktreeRoot: {}",
                    home.directory.path().join("worktrees").display()
                ),
                format!("repository: acme/app -> {}", checkout.display()),
                format!("choice: code \"コードレビュー\" -> {}", skill.display()),
                "github login: me".to_owned(),
                "pending (is:pr is:open archived:false user-review-requested:@me user:acme): 1"
                    .to_owned(),
            ]
        );
    }

    #[test]
    fn check_that_cannot_read_the_events_names_the_pr_after_what_it_found() {
        let home = ReviewHome::new();
        let mut lines = Vec::new();

        let checked = check(
            &home.env.paths.config,
            &home.env,
            &|call| home.answer(call, "not json"),
            &StopRequest::default(),
            &mut |line| lines.push(line.to_owned()),
        );

        let error = checked.expect_err("the events are unreadable");

        assert!(error.starts_with("issue events of acme/app#3: "), "{error}");
        assert_eq!(
            lines.last().map(String::as_str),
            Some("pending (is:pr is:open archived:false user-review-requested:@me user:acme): 1")
        );
    }

    #[test]
    fn smoke_without_opening_prints_the_prompt_the_worktree_and_the_link() {
        let home = ReviewHome::new();
        let mut lines = Vec::new();
        let smoke_run = Smoke {
            config: &home.env.paths.config,
            pr: "https://github.com/acme/app/pull/3",
            requester: Some("tanaka"),
            no_open: true,
        };

        let smoked = smoke(
            &smoke_run,
            &home.env,
            &|call| home.answer(call, "[]"),
            &StopRequest::default(),
            &mut |line| lines.push(line.to_owned()),
        );

        assert_eq!(smoked, Ok(()));
        let worktree = home.directory.path().join(format!(
            "worktrees/acme/app/pr-3-{}",
            HEAD.get(..12).unwrap_or_default()
        ));
        let prompt = "https://github.com/acme/app/pull/3 tanaka";
        let opened = format!(
            "pr-wakeの依頼ID: smoke:acme/app#3\n\n{prompt}\n\nコードは{}（{HEAD}に固定した専用worktree）を読んでください。branchやcheckoutは変更しないでください。\n\nレビュー結果はこのレビューチャットで回答してください。調査を分担する場合は、このチャットのサブエージェントを使ってください。",
            worktree.display()
        );
        assert_eq!(
            lines,
            [
                format!("pr: acme/app#3 T head={HEAD}"),
                "selection: chosen".to_owned(),
                "choice: code (code-review)".to_owned(),
                format!("prompt: {prompt}"),
                format!("worktree: {}", worktree.display()),
                format!(
                    "link when no chat can be started: {}",
                    new_chat_link(&opened, &home.directory.path().join("review-home"))
                ),
            ]
        );
        assert!(!home.ran("/x/open"), "--no-open must not open the link");
    }

    #[test]
    fn link_records_the_calling_chat_apart_from_the_watch_of_the_pr() {
        let home = ReviewHome::new();
        let now = "2026-11-13T00:00:00Z".parse().expect("parse the time");
        let pr = PrRef {
            repo: "acme/app".to_owned(),
            number: 3,
        };
        let watched = PrLink {
            pr: pr.clone(),
            url: "https://github.com/acme/app/pull/3".to_owned(),
            worker: "worker-chat".to_owned(),
            linked_at: "2026-11-12T00:00:00Z".parse().expect("parse the time"),
        };
        watch_record::record_link(&home.env.watch_state, &watched).expect("link the worker");

        let linked = link(
            &home.env,
            &|call| home.answer(call, "[]"),
            &StopRequest::default(),
            "https://github.com/acme/app/pull/3",
            Ok("review-chat".to_owned()),
            now,
        );

        assert_eq!(
            linked,
            Ok("linked acme/app#3 to chat review-chat; its re-requests are sent here".to_owned())
        );
        assert_eq!(
            review_record::load_chat(&home.env.paths, "acme/app", 3)
                .expect("read the chat")
                .map(|chat| chat.thread),
            Some("review-chat".to_owned())
        );
        assert_eq!(
            watch_record::load_link(&home.env.watch_state, &pr).expect("read the watch link"),
            Some(watched)
        );
    }

    #[rstest::rstest]
    #[case::other_t3("tanaka", Ok("t3:thread"), Some("not a T3 Code thread"))]
    #[case::other_no_chat(
        "tanaka",
        Err("CODEX_THREAD_ID is not set"),
        Some("CODEX_THREAD_ID is not set")
    )]
    #[case::own_login_case("ME", Ok("review-chat"), None)]
    #[case::own_t3("me", Ok("t3:thread"), None)]
    #[case::own_no_chat("me", Err("CODEX_THREAD_ID is not set"), None)]
    fn link_skips_own_pr_before_validating_the_chat(
        #[case] author: &str,
        #[case] caller: Result<&str, &str>,
        #[case] expected_error: Option<&str>,
    ) {
        let home = ReviewHome::new();
        home.author(author);

        let linked = link(
            &home.env,
            &|call| home.answer(call, "[]"),
            &StopRequest::default(),
            "acme/app#3",
            caller.map(str::to_owned).map_err(str::to_owned),
            Timestamp::UNIX_EPOCH,
        );

        if let Some(expected) = expected_error {
            let error = linked.expect_err("invalid chat");
            assert!(error.contains(expected), "{error}");
        } else {
            let text = linked.expect("own PR");
            assert!(text.starts_with("skipped acme/app#3"), "{text}");
        }

        assert_eq!(
            review_record::load_chat(&home.env.paths, "acme/app", 3).expect("read no chat"),
            None
        );
    }

    #[test]
    fn link_that_cannot_tell_the_author_is_refused_without_a_link() {
        let home = ReviewHome::new();
        let mut state = ReviewState::default();
        state.login = Some("me".to_owned());
        review_record::save_state(&home.env.paths, &state).expect("save the state");

        let linked = link(
            &home.env,
            &|call| {
                if call.arguments.iter().any(|argument| argument == "user") {
                    Err("gh: exit status 1".to_owned())
                } else {
                    home.answer(call, "[]")
                }
            },
            &StopRequest::default(),
            "acme/app#3",
            Ok("review-chat".to_owned()),
            Timestamp::UNIX_EPOCH,
        );

        assert!(linked.is_err(), "{linked:?}");
        assert_eq!(
            review_record::load_chat(&home.env.paths, "acme/app", 3).expect("read no chat"),
            None
        );
    }

    #[test]
    fn review_now_is_handed_over_only_with_batches_and_a_request_to_start() {
        for (name, batches, running, pr, expected) in [
            (
                "without_batches",
                false,
                true,
                None,
                Err("pr-wake review now needs batches"),
            ),
            (
                "stopped_queued_requests",
                true,
                false,
                None,
                Err("pr-wake review is not running"),
            ),
            (
                "stopped_pr",
                true,
                false,
                Some("acme/app#3"),
                Err("pr-wake review is not running"),
            ),
            (
                "queued_requests",
                true,
                true,
                None,
                Ok(("saved a request to start the queued reviews", None)),
            ),
            (
                "queued_pr",
                true,
                true,
                Some("https://github.com/acme/app/pull/3"),
                Ok((
                    "saved a request to start a review of acme/app#3",
                    Some("acme/app#3"),
                )),
            ),
            (
                "pr_without_a_request",
                true,
                true,
                Some("acme/app#4"),
                Err("acme/app#4 has no queued or reported review request"),
            ),
        ] {
            let home = ReviewHome::new();
            if batches {
                home.add_batches();
            }
            let mut state = ReviewState::default();
            state.apply_poll(vec![found(3)], Timestamp::UNIX_EPOCH, false);
            review_record::save_state(&home.env.paths, &state).expect("save the state");
            let _review = running.then(|| {
                review_record::hold_lock(&home.env.paths)
                    .expect("lock")
                    .expect("a free lock")
            });

            let handed = request_now(&home.env, pr, Timestamp::UNIX_EPOCH);

            let taken = review_record::take_now_requests(&home.env.paths)
                .expect("take the requests")
                .into_iter()
                .map(|request| request.map_err(|error| error.to_string()))
                .collect::<Vec<_>>();
            match expected {
                Ok((line, pr)) => {
                    assert_eq!(handed.as_deref(), Ok(line), "case: {name}");
                    assert_eq!(
                        taken,
                        [Ok(NowRequest {
                            pr: pr.map(str::to_owned)
                        })],
                        "case: {name}"
                    );
                }
                Err(text) => {
                    let error = handed.expect_err(name);
                    assert!(error.contains(text), "case: {name}: {error}");
                    assert_eq!(taken, [], "case: {name}");
                }
            }
        }
    }

    #[test]
    fn simultaneous_running_checks_do_not_make_a_stopped_review_look_running() {
        let home = ReviewHome::new();
        home.add_batches();
        let mut state = ReviewState::default();
        state.apply_poll(vec![found(3)], Timestamp::UNIX_EPOCH, false);
        review_record::save_state(&home.env.paths, &state).expect("save the state");
        let _check = review_record::hold_shared_lock(&home.env.paths)
            .expect("check the lock")
            .expect("review is stopped");

        for pr in [None, Some("acme/app#3")] {
            let error =
                request_now(&home.env, pr, Timestamp::UNIX_EPOCH).expect_err("review is stopped");
            assert!(error.contains("pr-wake review is not running"), "{error}");
        }
        let error = select(
            &home.env,
            "sel-1",
            &["acme/app#3@3".to_owned()],
            &|_| true,
            0,
        )
        .expect_err("review is stopped");

        assert!(error.contains("pr-wake review is not running"), "{error}");
        assert!(
            review_record::take_now_requests(&home.env.paths)
                .expect("read requests")
                .is_empty()
        );
        assert!(
            review_record::load_selection(&home.env.paths, "sel-1")
                .expect("read selection")
                .is_none()
        );
    }

    #[test]
    fn queue_before_a_successful_poll_is_an_error_rather_than_empty() {
        for (name, polled, error, expected) in [
            (
                "first_poll_failed",
                false,
                Some("HTTP 401: Bad credentials"),
                Err("the review could not poll GitHub yet: HTTP 401: Bad credentials"),
            ),
            (
                "first_poll_pending",
                false,
                None,
                Err("the review has not polled GitHub yet; try again after its first poll"),
            ),
            ("polled_and_empty", true, Some("HTTP 502"), Ok(0)),
        ] {
            let home = ReviewHome::new();
            let mut state = ReviewState::default();
            state.last_poll = polled.then_some(Timestamp::UNIX_EPOCH);
            state.last_error = error.map(str::to_owned);
            review_record::save_state(&home.env.paths, &state).expect("save the state");

            let listed = queue(&home.env.paths);

            assert_eq!(
                listed.map(|entries| entries.len()),
                expected.map_err(str::to_owned),
                "case: {name}"
            );
        }
    }

    #[test]
    fn queue_includes_the_linked_review_chat_for_its_pr() {
        let home = ReviewHome::new();
        let mut state = ReviewState::default();
        state.apply_poll(vec![found(3), found(4)], Timestamp::UNIX_EPOCH, false);
        state.last_poll = Some(Timestamp::UNIX_EPOCH);
        review_record::save_state(&home.env.paths, &state).expect("save the state");
        review_record::record_chat(
            &home.env.paths,
            &ReviewChat {
                repo: "acme/app".to_owned(),
                number: 3,
                thread: "chat-1".to_owned(),
                linked_at: "1970-01-01T00:00:00Z".to_owned(),
            },
        )
        .expect("link the chat");

        let entries = queue(&home.env.paths).expect("list the requests");
        let json = serde_json::to_value(entries).expect("serialize the queue");

        assert_eq!(json[0]["reviewThread"], "chat-1");
        assert!(json[1].get("reviewThread").is_none());
    }

    #[test]
    fn selection_needs_batches_and_a_running_review() {
        for (name, batches, running, expected) in [
            (
                "without_batches",
                false,
                true,
                "pr-wake review select needs batches",
            ),
            (
                "review_not_running",
                true,
                false,
                "pr-wake review is not running",
            ),
        ] {
            let home = ReviewHome::new();
            if batches {
                home.add_batches();
            }
            let _review = running.then(|| {
                review_record::hold_lock(&home.env.paths)
                    .expect("lock")
                    .expect("a free lock")
            });

            let selected = select(
                &home.env,
                "sel-1",
                &["acme/app#3@3".to_owned()],
                &|_| true,
                0,
            );

            let error = selected.expect_err(name);
            assert!(error.contains(expected), "case: {name}: {error}");
        }
    }

    #[test]
    fn selection_not_taken_in_time_is_pending_and_its_outcome_reads_the_same_when_read_again() {
        let home = ReviewHome::new();
        home.add_batches();
        let mut state = ReviewState::default();
        state.apply_poll(vec![found(3)], Timestamp::UNIX_EPOCH, false);
        review_record::save_state(&home.env.paths, &state).expect("save the state");
        let _review = review_record::hold_lock(&home.env.paths)
            .expect("lock")
            .expect("a free lock");
        review_record::record_run(&home.env.paths, "run-1").expect("record the run");
        let waits = AtomicUsize::new(0);
        let keys = ["acme/app#3@3".to_owned()];
        let id = "sel-1";

        let handed = select(
            &home.env,
            id,
            &keys,
            &|_| {
                waits.fetch_add(1, Ordering::SeqCst);
                true
            },
            2,
        )
        .expect("hand over the selection");
        let repeated = select(&home.env, id, &["acme/app#4@4".to_owned()], &|_| true, 0)
            .expect("read the same selection");
        let submitted = review_record::load_selection(&home.env.paths, id).expect("read it");
        let waiting = selection_outcome(&home.env, id, &|_| true, 0).expect("read the selection");
        let mut record = SelectionRecord::of(&keys);
        record.accepted = true;
        record.outcomes.insert(
            keys[0].clone(),
            SelectedOutcome::Started {
                thread: "chat-1".to_owned(),
            },
        );
        record.complete = true;
        review_record::save_selection(&home.env.paths, id, &record).expect("record it");
        let done = selection_outcome(&home.env, id, &|_| true, 0).expect("read the outcome");
        let again = selection_outcome(&home.env, id, &|_| true, 0).expect("read it again");

        assert_eq!(waits.load(Ordering::SeqCst), 2);
        assert_eq!(
            serde_json::to_value(&handed).expect("write the report"),
            serde_json::json!({
                "selection": "sel-1",
                "accepted": false,
                "complete": false,
                "requests": [{
                    "key": "acme/app#3@3",
                    "repo": "acme/app",
                    "number": 3,
                    "title": "PR 3",
                    "url": "https://github.com/acme/app/pull/3",
                    "outcome": "pending",
                }],
            })
        );
        assert_eq!(repeated, handed, "a repeated id reads the first selection");
        assert_eq!(waiting, handed, "a later read while waiting");
        assert_eq!(
            submitted,
            Some(SelectionRecord {
                run: "run-1".to_owned(),
                ..SelectionRecord::of(&keys)
            }),
            "a repeated id leaves the first submission as it was"
        );
        assert!(done.complete);
        assert_eq!(
            done.requests[0].link.as_deref(),
            Some("codex://threads/chat-1")
        );
        assert_eq!(
            again, done,
            "a complete selection is read again after its first read"
        );
    }

    #[test]
    fn send_without_a_bridge_is_not_sent() {
        let bridge = Bridge::new(
            Err("no socket".to_owned()),
            CallTimeouts::STANDARD,
            StopRequest::default(),
        );

        let delivery = send_to_chat(&bridge, "sender-chat", "review-chat", "review again");

        let Delivery::NotSent(reason) = delivery else {
            panic!("{delivery:?}");
        };

        assert!(reason.contains("not_sent: no socket"), "{reason}");
    }

    #[test]
    fn linked_review_uses_the_existing_bridge_send_operation() {
        use serde_json::json;
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            thread,
        };

        let directory = tempfile::tempdir().expect("create a directory");
        let path = directory.path().join("call.sock");
        let listener = UnixListener::bind(&path).expect("listen on socket");
        let server = thread::spawn(move || {
            let mut calls = Vec::new();
            for stream in listener.incoming().take(2) {
                let mut reader = BufReader::new(stream.expect("accept connection"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request");
                let request: Value = serde_json::from_str(&line).expect("parse request");
                let response = if request["query"] == "capabilities" {
                    json!({"version": 1, "outcome": "done", "operations": ["send_message_to_thread"]})
                } else {
                    calls.push(request);
                    json!({"version": 1, "outcome": "done"})
                };
                writeln!(reader.into_inner(), "{response}").expect("write response");
            }
            calls
        });
        let bridge = Bridge::new(Ok(path), CallTimeouts::STANDARD, StopRequest::default());
        let delivery = send_to_chat(&bridge, "sender", "review-chat", "review again");

        assert!(matches!(delivery, Delivery::Sent));
        let calls = server.join().expect("bridge ended");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["tool"], "send_message_to_thread");
        assert_eq!(calls[0]["arguments"]["threadId"], "review-chat");
    }

    impl ReviewHome {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("create a home");
            let root = directory.path();
            let skill = root.join(".codex/skills/code-review/SKILL.md");
            fs::create_dir_all(skill.parent().expect("a parent")).expect("create the skill");
            fs::write(&skill, "# code-review").expect("write the skill");
            let config = root.join("config/pr-wake/review.json");
            fs::create_dir_all(config.parent().expect("a parent")).expect("create the config");
            fs::write(
                &config,
                serde_json::json!({
                    "repositories": {"acme/app": "~/src/app"},
                    "worktreeRoot": "~/worktrees",
                    "commands": {
                        "gh": "/x/gh",
                        "git": "/x/git",
                        "alerter": "/x/alerter",
                        "open": "/x/open",
                        "osascript": "/x/osascript",
                    },
                    "choices": [{
                        "id": "code",
                        "label": "コードレビュー",
                        "skill": "code-review",
                        "prompt": "{{.PR.URL}} {{.Requester}}",
                    }],
                })
                .to_string(),
            )
            .expect("write the config");
            let env = ReviewEnv {
                home: root.to_owned(),
                codex_home: root.join(".codex"),
                user: None,
                paths: ReviewPaths {
                    config,
                    state: root.join("state/pr-wake/review"),
                },
                watch_state: root.join("state/harnexus-crew/watch"),
            };
            Self {
                directory,
                env,
                author: Mutex::new("tanaka".to_owned()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn answer(&self, call: &ToolCall<'_>, events: &str) -> Result<Vec<u8>, String> {
            let line = iter::once(call.program.as_os_str())
                .chain(call.arguments.iter().map(OsString::as_os_str))
                .map(|part| part.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.lock().expect("note the call").push(line.clone());
            let checkout = self.directory.path().join("src/app").display().to_string();
            let answer = match line.as_str() {
                "/x/gh api user" => r#"{"login":"me"}"#.to_owned(),
                "/x/gh api repos/acme/app/pulls/3" => format!(
                    r#"{{"number":3,"title":"T","html_url":"https://github.com/acme/app/pull/3","state":"open","additions":12,"deletions":3,"changed_files":2,"user":{{"login":"{}"}},"head":{{"sha":"{HEAD}"}},"base":{{"ref":"main","repo":{{"full_name":"acme/app"}}}}}}"#,
                    self.author.lock().expect("read the author")
                ),
                "/x/gh api --paginate repos/acme/app/issues/3/events?per_page=100" => events.to_owned(),
                _ if line.starts_with("/x/gh api --paginate -X GET search/issues") => {
                    r#"{"incomplete_results":false,"items":[{"number":3,"title":"T","updated_at":"u","repository_url":"https://api.github.com/repos/acme/app"}]}"#.to_owned()
                }
                _ if line.starts_with("/x/alerter ") => {
                    r#"{"activationType":"actionClicked","activationValue":"コードレビュー"}"#.to_owned()
                }
                _ if line == format!("/x/git -C {checkout} config --get remote.origin.url") => {
                    "git@github.com:acme/app.git\n".to_owned()
                }
                _ if line.starts_with(&format!("/x/git -C {checkout} ")) => String::new(),
                _ => return Err(format!("unexpected command: {line}")),
            };
            Ok(answer.into_bytes())
        }

        fn add_batches(&self) {
            let path = &self.env.paths.config;
            let mut config =
                serde_json::from_slice::<Value>(&fs::read(path).expect("read the config"))
                    .expect("a JSON config");
            config["batches"] = serde_json::json!({"readyAt": ["11:00", "16:00"]});
            fs::write(path, config.to_string()).expect("write the config");
        }

        fn author(&self, login: &str) {
            login.clone_into(&mut self.author.lock().expect("set the author"));
        }

        fn ran(&self, prefix: &str) -> bool {
            self.calls
                .lock()
                .expect("read the calls")
                .iter()
                .any(|line| line.starts_with(prefix))
        }
    }

    fn found(number: u64) -> Found {
        Found {
            key: format!("acme/app#{number}@{number}"),
            repo: "acme/app".to_owned(),
            number,
            title: format!("PR {number}"),
            requester: None,
            team: None,
        }
    }

    fn write_program(path: &Path, mode: u32) {
        fs::create_dir_all(path.parent().expect("a parent")).expect("create the directory");
        fs::write(path, "#!/bin/sh\n").expect("write the program");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set the mode");
    }
}
