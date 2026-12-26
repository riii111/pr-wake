use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, Scope},
    time::{Duration, SystemTime},
};

use jiff::{Timestamp, tz::TimeZone};

use super::{Launched, STOP_CHECK, Tools, ask_owner, github, launch};
use crate::{
    app::review::{
        PullDetails, PullRequest,
        batch::{
            Digest, NowRequest, Plan, ReportReason, Reviewers, SubmittedReview, due_slot, plan,
        },
        config::Choice,
        inbox::threads_to_clear,
        notice::Selection,
        parse_pr_ref,
        request::{
            SearchHit, current_request, pending_requests, pr_key, request_queries, still_requested,
        },
        selection::{SelectedOutcome, SelectionRecord, is_selection_id},
        state::{Found, PendingDigest, Request, ReviewState, Status},
    },
    infra::{
        alerter,
        gh::rest::GhRest,
        harnexus::{Created, NewChat},
        review_record::{self, ReviewPaths},
        stop::StopRequest,
    },
};

pub(super) struct DaemonDeps<'deps> {
    pub(super) tools: &'deps Tools<'deps>,
    pub(super) paths: &'deps ReviewPaths,
    pub(super) log: &'deps (dyn Fn(&str) + Sync),
    pub(super) now: &'deps (dyn Fn() -> Timestamp + Sync),
    pub(super) zone: &'deps TimeZone,
    // Tells whether the whole wait passed; a stop request cuts it short.
    pub(super) pause: &'deps (dyn Fn(Duration) -> bool + Sync),
    pub(super) stop: &'deps StopRequest,
    pub(super) replaced: Option<&'deps (dyn Fn() -> bool + Sync)>,
    // Names this run of the review, which a selection must be handed to.
    pub(super) run: &'deps str,
}

pub(super) struct Daemon<'deps> {
    deps: DaemonDeps<'deps>,
    // The one copy of the state; every change is saved before the lock is released.
    state: Mutex<ReviewState>,
    // Read and written while the state is locked, so a saved poll and its flag are seen together.
    first_poll_saved: AtomicBool,
    shown: Mutex<Shown>,
    wake: Wake,
    // Worktrees of one checkout are added one at a time, while other checkouts' reviews start beside them.
    checkouts: Mutex<HashMap<Option<PathBuf>, Arc<Mutex<()>>>>,
    // The latest record of each selection whose save failed, written again on later ticks so its known outcomes are not lost.
    unsaved: Mutex<HashMap<String, SelectionRecord>>,
}

#[derive(Default)]
struct Shown {
    notices: HashMap<String, ShownNotice>,
    sequence: u64,
}

struct ShownNotice {
    sequence: u64,
    // Requested to close the notification, for a newer request or a stop.
    close: StopRequest,
    replacing: bool,
}

// What a batch has done so far, and where the state's pending digests keep it.
#[derive(Default)]
struct KeptDigest {
    digest: Digest,
    pending: Option<usize>,
}

// A wake-up that is kept until the notify loop takes it, as a channel of one would be.
#[derive(Default)]
struct Wake {
    woken: Mutex<bool>,
    signal: Condvar,
}

const REPLACED: &str = "the review's program was replaced; exiting to be restarted";
const MAX_BACKOFF: Duration = Duration::from_mins(15);
const BATCH_CHECK: Duration = Duration::from_secs(1);
// Long enough for a lost answer to be read again, short enough that the records stay few.
const SELECTION_RETENTION: Duration = Duration::from_hours(7 * 24);

impl<'deps> Daemon<'deps> {
    pub(super) fn new(deps: DaemonDeps<'deps>, state: ReviewState) -> Self {
        Self {
            deps,
            state: Mutex::new(state),
            first_poll_saved: AtomicBool::new(false),
            shown: Mutex::new(Shown::default()),
            wake: Wake::default(),
            checkouts: Mutex::new(HashMap::new()),
            unsaved: Mutex::new(HashMap::new()),
        }
    }

    // Runs until a stop request, with every notification closed and every launch ended.
    pub(super) fn run(&self) -> Result<(), String> {
        self.recover()?;
        // Polling and notifying run on separate threads, so a notification awaiting the owner never delays a poll.
        thread::scope(|scope| {
            if self.deps.tools.config.batches.is_some() {
                scope.spawn(|| self.batch_loop());
            } else {
                scope.spawn(|| self.notify_loop(scope));
            }
            self.poll_loop()
        })
    }

    pub(super) fn recover(&self) -> Result<(), String> {
        let mut state = self.lock_state();
        state.recover((self.deps.now)());
        // The cache names each PR's request as the previous config resolved it, so the first poll reads them all again.
        state.prs.clear();
        let saved = self.save(&state);
        drop(state);
        saved?;
        self.close_interrupted_selections();
        Ok(())
    }

    fn poll_loop(&self) -> Result<(), String> {
        let interval = self.poll_interval();
        let mut failures = 0;
        loop {
            // Checked before each poll, so no poll runs on a program replaced while it slept.
            if self.deps.replaced.is_some_and(|replaced| replaced()) {
                self.log(REPLACED);
                self.deps.stop.request();
                return Err(REPLACED.to_owned());
            }

            let delay = match self.poll_once() {
                Ok(()) => {
                    failures = 0;
                    interval
                }
                Err(_) if self.deps.stop.is_requested() => return Ok(()),
                Err(error) => {
                    failures += 1;
                    let delay = backoff(interval, failures);
                    self.log(&format!(
                        "poll failed ({failures} in a row, next in {}s): {error}",
                        delay.as_secs()
                    ));
                    delay
                }
            };
            if !(self.deps.pause)(delay) {
                return Ok(());
            }
        }
    }

    pub(super) fn poll_once(&self) -> Result<(), String> {
        let (login, cache) = {
            let state = self.lock_state();
            (state.login.clone(), state.prs.clone())
        };
        let github = GhRest {
            run: self.deps.tools.run,
            gh: &self.deps.tools.commands.gh,
            stop: self.deps.stop,
        };
        let config = &self.deps.tools.config;

        let login = match login {
            Some(login) => login,
            None => github
                .current_login()
                .map_err(|error| self.record_error(error))?,
        };
        let mut hits = Vec::new();
        for query in request_queries(&config.owners(), &config.teams) {
            hits.extend(
                github
                    .search_pull_requests(&query)
                    .map_err(|error| self.record_error(error))?,
            );
        }
        // Only a batch queues requests for a later choice, so only then is each one named after the reviewers GitHub asks now.
        let live_targets = config.batches.is_some();
        let pending = pending_requests(hits, &cache, &login, &config.teams, |hit| {
            let requests = github.review_requests(&hit.repo, hit.number)?;
            let live = live_targets
                .then(|| {
                    github
                        .pull_request(&hit.repo, hit.number)
                        .map(|pull| pull.live)
                })
                .transpose()?;
            Ok((requests, live))
        })
        .map_err(|error| self.record_error(error))?;

        let now = (self.deps.now)();
        let pending_count = pending.found.len();
        let mut state = self.lock_state();
        let baseline = state.is_new();
        let added = state.apply_poll(pending.found, now, baseline);
        state.login = Some(login);
        state.prs = pending.prs;
        state.last_poll = Some(now);
        state.last_error = None;
        let saved = self.save(&state);
        if saved.is_ok() {
            self.first_poll_saved.store(true, Ordering::Relaxed);
        }
        drop(state);
        saved?;

        if baseline {
            self.log(&format!(
                "recorded {pending_count} pending requests as the baseline; only later requests are notified"
            ));
        }
        for key in added {
            self.log(&format!("new request {key}"));
        }
        if self.deps.tools.config.batches.is_some() {
            self.clear_inbox(&github);
        }
        self.wake.signal();
        Ok(())
    }

    fn clear_inbox(&self, github: &GhRest<'_>) {
        // A new repository should not need a config edit, so include accepted requests even without a configured checkout.
        let tracked = self.lock_state().tracked_prs((self.deps.now)());
        if tracked.is_empty() {
            return;
        }
        let threads = match github.unread_notifications() {
            Ok(threads) => threads,
            Err(error) => {
                self.log(&format!("GitHub notifications: {error}"));
                return;
            }
        };
        for thread in threads_to_clear(&threads, &tracked) {
            let cleared = github
                .unsubscribe_thread(&thread.id)
                .and_then(|()| github.mark_thread_done(&thread.id));
            let (repo, number) = thread.pr.clone().unwrap_or_default();
            match cleared {
                Ok(()) => self.log(&format!(
                    "{repo}#{number}: cleared GitHub notification {} ({})",
                    thread.id, thread.reason
                )),
                Err(error) => self.log(&format!(
                    "{repo}#{number}: GitHub notification {}: {error}",
                    thread.id
                )),
            }
        }
    }

    fn batch_loop(&self) {
        while !self.deps.stop.is_requested() {
            self.batch_once();
            if !(self.deps.pause)(BATCH_CHECK) {
                return;
            }
        }
    }

    pub(super) fn batch_once(&self) {
        let Some(batches) = &self.deps.tools.config.batches else {
            return;
        };
        match review_record::take_now_requests(self.deps.paths) {
            Ok(requests) => {
                for request in requests {
                    match request {
                        Ok(NowRequest { pr: Some(pr) }) => self.start_now(&pr),
                        Ok(NowRequest { pr: None }) => self.run_batch((self.deps.now)()),
                        Err(error) => self.log(&format!("review now: {error}")),
                    }
                }
            }
            Err(error) => self.log(&format!("review now: {error}")),
        }
        self.take_selections();

        let now = (self.deps.now)().to_zoned_datetime(self.deps.zone.clone());
        let mut state = self.lock_state();
        if let Some(slot) = self
            .first_poll_saved
            .load(Ordering::Relaxed)
            .then(|| due_slot(batches, &now, state.last_batch))
            .flatten()
        {
            // Saved before any review starts, so a restart within the slot does not run it again.
            let before = state.last_batch.replace(slot.start);
            let saved = self.save(&state);
            if saved.is_err() {
                state.last_batch = before;
            }
            drop(state);
            match saved {
                Ok(()) => self.run_batch(slot.ready),
                Err(error) => self.log(&format!("batch not run: save state: {error}")),
            }
        } else {
            drop(state);
        }
        self.show_due_digests();
    }

    fn run_batch(&self, ready: Timestamp) {
        let (login, queued) = {
            let state = self.lock_state();
            (
                state.login.clone().unwrap_or_default(),
                state.queued_in_order(),
            )
        };
        let mut kept = KeptDigest::default();
        // One request at a time, so a stop cuts short at most the one in flight and the rest stay queued.
        for request in queued {
            if self.deps.stop.is_requested() {
                break;
            }
            let key = &request.found.key;
            let outcome = match self.check_selected(key, &login) {
                Ok((pull, plan)) => match self.claim_selected(key) {
                    Ok(claimed) => self.apply_plan(&claimed, plan, pull.pr),
                    Err(outcome) => outcome,
                },
                Err(outcome) => outcome,
            };
            self.log(&format!("batch: {key}: {outcome:?}"));
            // Saved after each request, so a stop in the middle still shows what was done.
            if !matches!(
                outcome,
                SelectedOutcome::NotQueued { .. } | SelectedOutcome::Stopped
            ) {
                self.keep_digest(&mut kept, &request.found, &outcome, ready);
            }
        }
        let digest = kept.digest;
        self.log(&format!(
            "batch: {} started, {} reported, {} failed",
            digest.started.len(),
            digest.reported.len(),
            digest.failed
        ));
    }

    fn start_now(&self, pr: &str) {
        let (repo, number) = match parse_pr_ref(pr) {
            Ok(pr) => pr,
            Err(error) => {
                self.log(&format!("review now: {error}"));
                return;
            }
        };
        let key = self
            .lock_state()
            .startable(&repo, number)
            .map(|request| request.found.key.clone());
        let Some(key) = key else {
            self.log(&format!(
                "review now: {repo}#{number} has no queued or reported request"
            ));
            return;
        };
        let Some(request) = self.claim_key(key, &[Status::Queued, Status::Reported]) else {
            return;
        };
        // `review now --pr` starts the PR whatever was reviewed before.
        let pr = self.read_pull(&request.found).map(|pull| pull.pr);
        let outcome = self.start_listed(&request, pr, false);
        self.keep_digest(
            &mut KeptDigest::default(),
            &request.found,
            &outcome,
            (self.deps.now)(),
        );
    }

    fn take_selections(&self) {
        self.save_unsaved_selections();
        let ids = match review_record::selection_ids(self.deps.paths) {
            Ok(ids) => ids,
            Err(error) => {
                self.log(&format!("selections: {error}"));
                return;
            }
        };
        for (id, _) in ids {
            if self.deps.stop.is_requested() {
                return;
            }
            // An unreadable record is reported to whoever reads it, so it is not logged here every second.
            if let Ok(Some(record)) = review_record::load_selection(self.deps.paths, &id)
                && !record.accepted
                && !record.complete
                && is_selection_id(&id)
                && !self
                    .unsaved
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains_key(&id)
            {
                self.start_selected(&id, record);
            }
        }
    }

    fn start_selected(&self, id: &str, mut record: SelectionRecord) {
        // A selection made for an earlier run waited while no review ran, so it is closed with nothing started.
        if record.run != self.deps.run {
            record.close(&SelectedOutcome::Stopped);
            self.log(&format!(
                "selection {id}: made for the earlier run {}, so nothing is started",
                record.run
            ));
            self.save_selection(id, &record);
            return;
        }
        record.accepted = true;
        // Nothing starts untracked, so a selection whose acceptance cannot be written stays waiting.
        if let Err(error) = review_record::save_selection(self.deps.paths, id, &record) {
            self.log(&format!("selection {id}: not started: {error}"));
            return;
        }
        let login = self.lock_state().login.clone().unwrap_or_default();
        for key in record.keys.clone() {
            if self.deps.stop.is_requested() {
                break;
            }
            let outcome = match self.check_selected(&key, &login) {
                Err(outcome) => outcome,
                Ok((pull, plan)) => {
                    record.in_flight = Some(key.clone());
                    if let Err(error) = review_record::save_selection(self.deps.paths, id, &record)
                    {
                        self.log(&format!("selection {id}: {key} not started: {error}"));
                        record.in_flight = None;
                        break;
                    }
                    match self.claim_selected(&key) {
                        // The Skill returns each outcome in the conversation it was chosen from, so no report chat is kept for a selection.
                        Ok(request) => self.apply_plan(&request, plan, pull.pr),
                        Err(outcome) => outcome,
                    }
                }
            };
            self.log(&format!("selection {id}: {key}: {outcome:?}"));
            record.in_flight = None;
            record.outcomes.insert(key, outcome);
            self.save_selection(id, &record);
        }
        record.close(&SelectedOutcome::Stopped);
        self.save_selection(id, &record);
    }

    fn queued_request(&self, key: &str) -> Result<Request, SelectedOutcome> {
        let state = self.lock_state();
        let newer = state.newer_request(key).map(str::to_owned);
        match state.requests.get(key) {
            Some(request) if request.status == Status::Queued && newer.is_none() => {
                Ok(request.clone())
            }
            request => Err(SelectedOutcome::NotQueued {
                status: request.map(|request| request.status),
                newer,
            }),
        }
    }

    // The pull request and the plan of a queued request that GitHub still asks of the owner.
    fn check_selected(
        &self,
        key: &str,
        login: &str,
    ) -> Result<(PullDetails, Plan), SelectedOutcome> {
        let found = self.queued_request(key)?.found;
        let unverified = |error: String| SelectedOutcome::Failed {
            error: format!("could not check the request on GitHub, so it stays queued: {error}"),
            thread: None,
        };
        if login.is_empty() {
            return Err(unverified("the login is unknown".to_owned()));
        }
        let github = github(self.deps.tools, self.deps.stop);
        let teams = &self.deps.tools.config.teams;
        // Read before the request is checked, so a withdrawal or a re-request while the reviews are read is still caught.
        let reviews = github.reviews(&found.repo, found.number);
        // Read without the poll's cache, as the queue the owner chose from may predate a withdrawal or a re-request.
        let pull = github
            .pull_request(&found.repo, found.number)
            .map_err(unverified)?;
        let events = github
            .review_requests(&found.repo, found.number)
            .map_err(unverified)?;
        // The reads above leave the request queued, so a poll meanwhile can still withdraw or replace it.
        self.queued_request(key)?;
        let hit = SearchHit {
            repo: found.repo.clone(),
            number: found.number,
            title: found.title.clone(),
            updated_at: String::new(),
        };
        let current = current_request(&events, Some(&pull.live), &hit, login, teams);
        if current.key != found.key {
            return Err(SelectedOutcome::NotQueued {
                status: None,
                newer: Some(current.key),
            });
        }
        if !still_requested(&pull.live, &current, login, teams) {
            return Err(SelectedOutcome::NotQueued {
                status: Some(Status::Withdrawn),
                newer: None,
            });
        }
        let plan = self.plan(&found, &pull, reviews, login);
        Ok((pull, plan))
    }

    fn claim_selected(&self, key: &str) -> Result<Request, SelectedOutcome> {
        // A poll that supersedes or withdraws the request takes it out of the queue under the same lock, so the claim refuses it.
        if let Some(request) = self.claim_key_if_current(key.to_owned(), &[Status::Queued], true) {
            return Ok(request);
        }
        let state = self.lock_state();
        let status = state.requests.get(key).map(|request| request.status);
        let newer = state.newer_request(key).map(str::to_owned);
        drop(state);
        if status == Some(Status::Queued) && newer.is_none() {
            return Err(SelectedOutcome::Failed {
                error: "the state could not be saved, so it stays queued".to_owned(),
                thread: None,
            });
        }
        Err(SelectedOutcome::NotQueued { status, newer })
    }

    fn close_interrupted_selections(&self) {
        let ids = match review_record::selection_ids(self.deps.paths) {
            Ok(ids) => ids,
            Err(error) => {
                self.log(&format!("selections: {error}"));
                return;
            }
        };
        let now = SystemTime::now();
        for (id, written) in ids {
            let mut record = match review_record::load_selection(self.deps.paths, &id) {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(error) => {
                    self.log(&format!("selection {id}: {error}"));
                    continue;
                }
            };
            if record.complete {
                let old = written
                    .and_then(|written| now.duration_since(written).ok())
                    .is_some_and(|age| age > SELECTION_RETENTION);
                if old && let Err(error) = review_record::remove_selection(self.deps.paths, &id) {
                    self.log(&format!("selection {id}: {error}"));
                }
                continue;
            }
            // One made for this run is still to be taken.
            if record.run == self.deps.run {
                continue;
            }
            // Closed once and never resumed, as its launch may already have happened.
            // A request the recovery queued again never reached its launch, so only another may have started.
            let in_flight = record.in_flight.as_ref().and_then(|key| {
                self.lock_state()
                    .requests
                    .get(key)
                    .map(|request| request.status)
            });
            record.close(if in_flight == Some(Status::Queued) {
                &SelectedOutcome::Stopped
            } else {
                &SelectedOutcome::Unconfirmed
            });
            self.log(&format!("selection {id}: closed after the review ended"));
            self.save_selection(&id, &record);
        }
    }

    fn save_selection(&self, id: &str, record: &SelectionRecord) {
        let mut unsaved = self.unsaved.lock().unwrap_or_else(PoisonError::into_inner);
        match review_record::save_selection(self.deps.paths, id, record) {
            Ok(()) => {
                unsaved.remove(id);
            }
            Err(error) => {
                self.log(&format!("selection {id}: {error}"));
                // Only the batch thread writes a selection after it is taken, so the record kept here is never older than the file.
                unsaved.insert(id.to_owned(), record.clone());
            }
        }
    }

    fn save_unsaved_selections(&self) {
        let unsaved = self
            .unsaved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for (id, record) in unsaved {
            self.save_selection(&id, &record);
        }
    }

    fn keep_digest(
        &self,
        kept: &mut KeptDigest,
        found: &Found,
        outcome: &SelectedOutcome,
        ready: Timestamp,
    ) {
        kept.digest.add(found, outcome);
        let mut state = self.lock_state();
        let before = state.pending_digests.clone();
        let digests = &mut state.pending_digests;
        // Only the batch thread adds or removes digests, so the index stays valid while the batch runs.
        if let Some(pending) = kept.pending.and_then(|index| digests.get_mut(index)) {
            pending.digest = kept.digest.clone();
        } else {
            kept.pending = Some(digests.len());
            digests.push(PendingDigest {
                ready,
                digest: kept.digest.clone(),
            });
        }
        let saved = self.save(&state);
        if saved.is_err() {
            state.pending_digests = before;
        }
        drop(state);
        self.log_saved(saved.map_err(|error| format!("save state: {error}")));
    }

    fn show_due_digests(&self) {
        let now = (self.deps.now)();
        loop {
            // A stop may have cut a notification short, so what is left is shown after the restart.
            if self.deps.stop.is_requested() {
                return;
            }
            let due = self
                .lock_state()
                .pending_digests
                .iter()
                .enumerate()
                .find(|(_, pending)| pending.ready <= now)
                .map(|(index, pending)| (index, pending.clone()));
            let Some((index, pending)) = due else {
                return;
            };
            if let Err(error) = self.report_digest(&pending) {
                self.log(&format!("batch notification: {error}"));
                // A stop may have kept osascript from running, so the digest stays for the restarted review.
                if self.deps.stop.is_requested() {
                    return;
                }
            }

            let mut state = self.lock_state();
            // Removed even when it failed otherwise or was not saved, so a broken osascript or disk never repeats it every second.
            state.pending_digests.remove(index);
            let saved = self.save(&state);
            drop(state);
            self.log_saved(saved.map_err(|error| format!("save state: {error}")));
        }
    }

    fn read_pull(&self, found: &Found) -> Result<PullDetails, String> {
        github(self.deps.tools, self.deps.stop).pull_request(&found.repo, found.number)
    }

    fn plan(
        &self,
        found: &Found,
        pull: &PullDetails,
        reviews: Result<Vec<SubmittedReview>, String>,
        login: &str,
    ) -> Plan {
        match reviews {
            Ok(reviews) => plan(
                &Reviewers {
                    author: pull.author.clone(),
                    requested: pull.requested.clone(),
                    reviews,
                },
                login,
            ),
            Err(error) => {
                self.log(&format!("{}: reviewers: {error}; starting it", found.key));
                Plan::Start
            }
        }
    }

    fn apply_plan(&self, request: &Request, plan: Plan, pr: PullRequest) -> SelectedOutcome {
        let key = &request.found.key;
        match plan {
            Plan::Report(reason) => {
                self.log_saved(self.update(key, |request| request.status = Status::Reported));
                self.log(&format!("{key}: only reported ({reason:?})"));
                SelectedOutcome::Reported { reason }
            }
            Plan::Start => self.start_listed(request, Ok(pr), true),
        }
    }

    fn start_listed(
        &self,
        request: &Request,
        pr: Result<PullRequest, String>,
        skip_reviewed: bool,
    ) -> SelectedOutcome {
        let choices = &self.deps.tools.config.choices;
        // No notification asks for a choice in a batch, so a linked PR keeps its earlier one and any other takes the first, which the config always has.
        let choice = self.linked_choice(request).unwrap_or(&choices[0]);
        self.start(request, choice, pr, skip_reviewed)
    }

    fn report_digest(&self, pending: &PendingDigest) -> Result<(), String> {
        let tools = self.deps.tools;
        let ready = pending.ready.to_zoned_datetime(self.deps.zone.clone());
        let title = format!("レビュー報告｜{}", ready.strftime("%m/%d %H:%M"));
        let prompt = pending.digest.report_prompt();
        let created = (tools.create)(
            &NewChat {
                project: &tools.config.chat_home,
                title: &title,
                prompt: &prompt,
            },
            self.deps.stop,
        );
        match created {
            Created::Started(chat) => self.log(&format!("batch report: chat {chat}")),
            // The chat may exist, so the digest is not shown again in a notification.
            Created::Unknown(reason) => self.log(&format!(
                "batch report: the chat could not be confirmed; check Codex App: {reason}"
            )),
            Created::NotSent(reason) => {
                self.log(&format!("batch report: no chat, so notifying: {reason}"));
                return self.notify_digest(&pending.digest);
            }
        }
        Ok(())
    }

    fn notify_digest(&self, digest: &Digest) -> Result<(), String> {
        let tools = self.deps.tools;
        alerter::notify_outcome(
            tools.run,
            &tools.commands.osascript,
            &digest.subtitle(),
            &digest.message(),
            self.deps.stop,
        )
    }

    // Bounds the alerter processes without letting unanswered notifications block new requests.
    pub(super) fn notify_loop<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        loop {
            if self.deps.stop.is_requested() {
                // The requests stay notifying and are shown again after the restart.
                for notice in self.lock_shown().notices.values() {
                    notice.close.request();
                }
                return;
            }

            // Taken before the notification slots are counted, as it needs none and must not close another request's notification.
            if let Some((request, choice)) = self.claim_linked() {
                scope.spawn(move || self.resend(&request, choice));
                continue;
            }

            let mut shown = self.lock_shown();
            let full = shown.notices.len() >= self.deps.tools.config.max_notifications;
            // One notification is closed per waiting request; a closing one already makes room.
            let replacing = shown
                .notices
                .values()
                .filter(|notice| notice.replacing)
                .count();
            if full && replacing < self.queued_count() {
                self.close_oldest(&mut shown);
            }
            drop(shown);

            if !full && let Some(request) = self.claim() {
                let close = StopRequest::default();
                {
                    let mut shown = self.lock_shown();
                    shown.sequence += 1;
                    let sequence = shown.sequence;
                    shown.notices.insert(
                        request.found.key.clone(),
                        ShownNotice {
                            sequence,
                            close: close.clone(),
                            replacing: false,
                        },
                    );
                }
                scope.spawn(move || self.handle(&request, &close));
                continue;
            }
            self.wake.wait(self.deps.stop);
        }
    }

    pub(super) fn queued_count(&self) -> usize {
        self.lock_state().queued_count()
    }

    fn handle(&self, request: &Request, close: &StopRequest) {
        let chosen = self.ask(request, close);
        self.lock_shown().notices.remove(&request.found.key);
        self.wake.signal();
        // Saved before the pull is read, so a restart meanwhile never shows the answered notification again.
        if let Some(choice) = chosen
            && self.save_launching(request, choice).is_ok()
        {
            // Read after the choice, so the review is pinned to the head at the time the owner chose.
            let pr = self.read_pull(&request.found).map(|pull| pull.pr);
            self.launch_saved(request, choice, pr, false);
        }
    }

    fn ask(&self, request: &Request, close: &StopRequest) -> Option<&'deps Choice> {
        let tools = self.deps.tools;
        let key = &request.found.key;
        let found = &request.found;
        let size = GhRest {
            run: tools.run,
            gh: &tools.commands.gh,
            stop: close,
        }
        .pull_request(&found.repo, found.number)
        .map(|pull| pull.size)
        .inspect_err(|error| self.log(&format!("{key}: size: {error}")))
        .ok();
        let answer = ask_owner(tools, found, size.as_ref(), close, &mut |line| {
            self.log(&format!("{key}: {line}"));
        });

        // A stop leaves the request notifying, so it is shown again after the restart.
        if self.deps.stop.is_requested() {
            return None;
        }
        // A choice made just before the notification was closed still counts.
        if close.is_requested() && !matches!(answer, Ok(Selection::Chosen(_))) {
            self.log_saved(self.update(key, |request| request.status = Status::Replaced));
            self.log(&format!("{key}: replaced by a newer request"));
            return None;
        }
        let selection = match answer {
            Ok(selection) => selection,
            Err(error) => {
                self.log(&format!("notify {key}: {error}"));
                // Queued again after a poll interval rather than retried in a tight loop.
                if (self.deps.pause)(self.poll_interval()) {
                    self.log_saved(self.update(key, |request| {
                        request.status = Status::Queued;
                        request.error = Some(error);
                    }));
                }
                return None;
            }
        };
        let status = match selection {
            Selection::Chosen(index) => return tools.config.choices.get(index),
            Selection::Declined => Status::Declined,
            Selection::TimedOut => Status::Timeout,
            Selection::Dismissed | Selection::Opened => Status::Dismissed,
        };
        self.log_saved(self.update(key, |request| request.status = status));
        self.log(&format!("{key}: {}", selection.name()));
        None
    }

    fn linked_choice(&self, request: &Request) -> Option<&'deps Choice> {
        let tools = self.deps.tools;
        let found = &request.found;
        match review_record::load_chat(&tools.paths, &found.repo, found.number) {
            Ok(Some(_)) => {}
            Ok(None) => return None,
            // The launch reports an unreadable link, so the owner is asked as before.
            Err(error) => {
                self.log(&format!("{}: read the linked chat: {error}", found.key));
                return None;
            }
        }

        // No notification asks for a choice here, so the latest launched review of the PR supplies it.
        let pr = pr_key(&found.repo, found.number);
        let earlier = self
            .lock_state()
            .requests
            .values()
            .filter(|earlier| {
                earlier.found.key != found.key
                    && earlier.status == Status::Launched
                    && pr_key(&earlier.found.repo, earlier.found.number) == pr
            })
            .max_by_key(|earlier| earlier.updated_at)
            .and_then(|earlier| earlier.choice.clone())?;
        tools
            .config
            .choices
            .iter()
            .find(|choice| choice.id == earlier)
    }

    fn resend(&self, request: &Request, choice: &Choice) {
        self.log(&format!(
            "{}: re-request of a linked PR, sent with {} without asking",
            request.found.key, choice.id
        ));
        let pr = self.read_pull(&request.found).map(|pull| pull.pr);
        if matches!(
            self.start(request, choice, pr, false),
            SelectedOutcome::SentToLinked { .. }
        ) {
            self.report(request, "再レビューを紐づけ済みのチャットへ送りました");
        }
    }

    // `skip_reviewed` reports a head a newer request already began reviewing instead of starting it again.
    fn start(
        &self,
        request: &Request,
        choice: &Choice,
        pr: Result<PullRequest, String>,
        skip_reviewed: bool,
    ) -> SelectedOutcome {
        if let Err(outcome) = self.save_launching(request, choice) {
            return outcome;
        }
        self.launch_saved(request, choice, pr, skip_reviewed)
    }

    // Saved before the App opens, so a restart never opens a second chat.
    fn save_launching(&self, request: &Request, choice: &Choice) -> Result<(), SelectedOutcome> {
        let key = &request.found.key;
        let launching = self.update(key, |request| {
            request.status = Status::Launching;
            request.choice = Some(choice.id.clone());
            request.error = None;
        });
        if let Err(error) = launching {
            self.log(&format!("{key}: not launched: {error}"));
            self.report_failure(request, &error);
            return Err(SelectedOutcome::Failed {
                error,
                thread: None,
            });
        }
        self.log(&format!("{key}: chose {}", choice.id));
        Ok(())
    }

    fn launch_saved(
        &self,
        request: &Request,
        choice: &Choice,
        pr: Result<PullRequest, String>,
        skip_reviewed: bool,
    ) -> SelectedOutcome {
        let found = &request.found;
        let key = &found.key;
        let launched = {
            let checkout = self.checkout_lock(&found.repo);
            let _one_at_a_time = checkout.lock().unwrap_or_else(PoisonError::into_inner);
            let launched = match pr {
                Ok(pr) if skip_reviewed && self.reviewed_at(key, &pr.head_sha) => Launched {
                    head: Some(pr.head_sha),
                    worktree: None,
                    outcome: SelectedOutcome::Reported {
                        reason: ReportReason::AlreadyReviewed,
                    },
                    review_started: false,
                },
                Ok(pr) => launch(self.deps.tools, choice, found, &pr, self.deps.stop),
                Err(error) => Launched {
                    head: None,
                    worktree: None,
                    outcome: SelectedOutcome::Failed {
                        error,
                        thread: None,
                    },
                    review_started: false,
                },
            };
            // Saved before the lock is released, so the next launch in this process already sees its proof.
            self.record_launched(key, &launched);
            launched
        };

        self.log_launched(key, &launched);
        if let SelectedOutcome::Failed { error, .. } = &launched.outcome {
            self.report_failure(request, error);
        }
        launched.outcome
    }

    fn record_launched(&self, key: &str, launched: &Launched) {
        let worktree = launched
            .worktree
            .as_ref()
            .map(|worktree| worktree.to_string_lossy().into_owned());
        self.log_saved(self.update(key, |request| {
            request.head_sha.clone_from(&launched.head);
            request.worktree = worktree;
            request.review_started = launched.review_started;
            match &launched.outcome {
                // Handled rather than left queued, so the next batch does not find it again.
                SelectedOutcome::Reported { .. } => request.status = Status::Reported,
                SelectedOutcome::Failed { error, .. } => {
                    request.status = Status::Failed;
                    request.error = Some(error.clone());
                }
                SelectedOutcome::Started { .. }
                | SelectedOutcome::SentToLinked { .. }
                | SelectedOutcome::Opened { .. }
                | SelectedOutcome::NotQueued { .. }
                | SelectedOutcome::Stopped
                | SelectedOutcome::Unconfirmed => request.status = Status::Launched,
            }
        }));
    }

    fn log_launched(&self, key: &str, launched: &Launched) {
        let head = launched.head.as_deref().unwrap_or_default();
        let worktree = launched
            .worktree
            .as_ref()
            .map_or_default(|worktree| worktree.to_string_lossy().into_owned());
        match &launched.outcome {
            SelectedOutcome::SentToLinked { thread } => self.log(&format!(
                "{key}: sent to chat {thread} for {worktree} at {head}"
            )),
            SelectedOutcome::Started { thread } => {
                self.log(&format!("{key}: started chat {thread} at {head}"));
            }
            SelectedOutcome::Opened { reason } => self.log(&format!(
                "{key}: opened {worktree} at {head}, as no chat could be started: {}",
                reason.as_deref().unwrap_or_default()
            )),
            SelectedOutcome::Reported { .. } => self.log(&format!(
                "{key}: only reported, as a newer request's review already started at {head}"
            )),
            SelectedOutcome::Failed { error, .. } => {
                self.log(&format!("{key}: launch failed: {error}"));
            }
            SelectedOutcome::NotQueued { .. }
            | SelectedOutcome::Stopped
            | SelectedOutcome::Unconfirmed => {}
        }
    }

    fn reviewed_at(&self, key: &str, head: &str) -> bool {
        self.lock_state().reviewed_at(key, head)
    }

    fn checkout_lock(&self, repo: &str) -> Arc<Mutex<()>> {
        let mut checkouts = self
            .checkouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            checkouts
                .entry(self.deps.tools.config.checkout_of(repo))
                .or_default(),
        )
    }

    // The oldest queued request becomes notifying, saved before it is shown.
    fn claim(&self) -> Option<Request> {
        let key = self.lock_state().next_queued()?.to_owned();
        self.claim_key(key, &[Status::Queued])
    }

    fn claim_linked(&self) -> Option<(Request, &'deps Choice)> {
        let queued = self.lock_state().queued_in_order();
        queued.into_iter().find_map(|request| {
            let choice = self.linked_choice(&request)?;
            let claimed = self.claim_key(request.found.key, &[Status::Queued])?;
            Some((claimed, choice))
        })
    }

    fn claim_key(&self, key: String, from: &[Status]) -> Option<Request> {
        self.claim_key_if_current(key, from, false)
    }

    fn claim_key_if_current(&self, key: String, from: &[Status], current: bool) -> Option<Request> {
        let mut state = self.lock_state();
        if current && state.newer_request(&key).is_some() {
            return None;
        }
        let now = (self.deps.now)();
        let before = state
            .requests
            .get(&key)
            .filter(|request| from.contains(&request.status))?
            .clone();
        let claimed = Request {
            status: Status::Notifying,
            updated_at: now,
            ..before.clone()
        };
        state.requests.insert(key.clone(), claimed.clone());
        let saved = self.save(&state);
        if saved.is_err() {
            // Left queued, so the next wake-up tries again.
            state.requests.insert(key, before);
        }
        drop(state);
        match saved {
            Ok(()) => Some(claimed),
            Err(error) => {
                self.log(&format!("save state: {error}"));
                None
            }
        }
    }

    fn update(&self, key: &str, change: impl FnOnce(&mut Request)) -> Result<(), String> {
        let mut state = self.lock_state();
        let now = (self.deps.now)();
        let Some(before) = state.requests.get(key).cloned() else {
            return Err("request is not in the state".to_owned());
        };
        let mut changed = before.clone();
        change(&mut changed);
        changed.updated_at = now;
        state.requests.insert(key.to_owned(), changed);
        let saved = self.save(&state);
        // A change that cannot be saved is undone, so the state in memory stays the one on disk.
        if saved.is_err() {
            state.requests.insert(key.to_owned(), before);
        }
        drop(state);
        saved.map_err(|error| format!("save state: {error}"))
    }

    fn record_error(&self, error: String) -> String {
        let mut state = self.lock_state();
        state.last_error = Some(error.clone());
        let saved = self.save(&state);
        drop(state);
        match saved {
            Ok(()) => error,
            Err(saved) => format!("{error}\n{saved}"),
        }
    }

    fn close_oldest(&self, shown: &mut Shown) {
        let oldest = shown
            .notices
            .iter_mut()
            .filter(|(_, notice)| !notice.replacing)
            .min_by_key(|(_, notice)| notice.sequence);
        if let Some((key, notice)) = oldest {
            notice.replacing = true;
            self.log(&format!("{key}: closing to show a newer request"));
            notice.close.request();
        }
    }

    fn report_failure(&self, request: &Request, error: &str) {
        self.report(request, &format!("レビューを開始できませんでした: {error}"));
    }

    fn report(&self, request: &Request, message: &str) {
        let tools = self.deps.tools;
        let found = &request.found;
        let reported = alerter::notify_outcome(
            tools.run,
            &tools.commands.osascript,
            &format!("{} #{}", found.repo, found.number),
            message,
            self.deps.stop,
        );
        if let Err(failure) = reported {
            self.log(&format!("{}: outcome notification: {failure}", found.key));
        }
    }

    fn save(&self, state: &ReviewState) -> Result<(), String> {
        review_record::save_state(self.deps.paths, state).map_err(|error| error.to_string())
    }

    fn log_saved(&self, saved: Result<(), String>) {
        if let Err(error) = saved {
            self.log(&error);
        }
    }

    fn log(&self, message: &str) {
        (self.deps.log)(message);
    }

    const fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.deps.tools.config.poll_interval_seconds)
    }

    fn lock_state(&self) -> MutexGuard<'_, ReviewState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_shown(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Wake {
    fn signal(&self) {
        *self.woken.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.signal.notify_one();
    }

    // Returns once woken or on a stop request, which it notices within the stop check.
    fn wait(&self, stop: &StopRequest) {
        let mut woken = self.woken.lock().unwrap_or_else(PoisonError::into_inner);
        while !*woken && !stop.is_requested() {
            woken = self
                .signal
                .wait_timeout(woken, STOP_CHECK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *woken = false;
    }
}

fn backoff(interval: Duration, failures: u32) -> Duration {
    let mut delay = interval;
    for _ in 0..failures {
        if delay >= MAX_BACKOFF {
            break;
        }
        delay = delay.saturating_mul(2);
    }
    delay.min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests;
