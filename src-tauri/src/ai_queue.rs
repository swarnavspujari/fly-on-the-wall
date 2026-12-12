//! The queue for the post-transcription AI pass (transcript cleanup, then item
//! extraction).
//!
//! The pass is enrichment: it must never hold up transcription. The
//! transcription worker (`scheduler::spawn`) only QUEUES a pass here and goes
//! straight on to the next job; a second worker drains this queue one pass at
//! a time. That keeps the rule "one foreground model task from this path at a
//! time", and it means a slow or runaway model costs the AI pass its own time
//! and nobody else's: the next meeting is transcribed meanwhile.
//!
//! The queue itself is in memory; the scheduler writes what is in it (waiting
//! and running) to a settings row after every change and reads it back at
//! startup (`scheduler::recover_ai_passes`), so a quit or restart loses no pass.
//!
//! A pass can be stopped from outside: the one running is cancelled when its
//! meeting is transcribed again or deleted, and `halt` stops them all (and
//! refuses new ones) for "Delete all my data". A pass whose model runs on this
//! computer is also put back (`RunningPass::put_back`) when a recording or a
//! transcription needs the machine; the model's finished answers are kept
//! ([`PassAnswers`]), so it carries on where it stopped. A halt only holds the
//! passes it stopped: `resume` puts them back if the wipe didn't happen, and
//! `discard_held` drops them once it has.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use fly_llm::{
    ChatRequest, ChatResponse, ChatStream, ConverseRequest, LLMProvider, StopReason, StreamEvent,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

/// Why a pass was queued; decides what it does and what happens when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiJobKind {
    /// Straight after a transcription: cleanup, then extraction. When it ends
    /// the transcript is final, so the semantic index, recording compression
    /// and the import's video copy are nudged too.
    AfterTranscription,
    /// "Review and allow": the pass again for a meeting that was skipped for
    /// missing cloud consent. The transcript was already final.
    ConsentRerun,
    /// Extraction alone, after the speakers changed (re-analyze, undo): the
    /// transcript text is untouched, so no cleanup, and the caller has
    /// already told the app it's done.
    ExtractOnly,
}

impl AiJobKind {
    /// What a pass of this kind covers: a meeting queued twice keeps the
    /// fuller one.
    fn rank(self) -> u8 {
        match self {
            AiJobKind::ExtractOnly => 0,
            AiJobKind::ConsentRerun => 1,
            AiJobKind::AfterTranscription => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiJob {
    pub meeting_id: String,
    pub kind: AiJobKind,
    /// Times a pass for this entry has started. Saved with the queue, so a
    /// pass that takes the app down every time it runs is given up on after
    /// a couple of launches (`scheduler::recover_ai_passes`). Rows saved
    /// before this existed read as 0.
    #[serde(default)]
    pub attempts: u32,
}

impl AiJob {
    pub fn new(meeting_id: impl Into<String>, kind: AiJobKind) -> Self {
        Self {
            meeting_id: meeting_id.into(),
            kind,
            attempts: 0,
        }
    }
}

#[derive(Default)]
struct Inner {
    pending: VecDeque<AiJob>,
    /// The pass the worker is running right now, and how to stop it.
    running: Option<(AiJob, Arc<Notify>)>,
    /// The running pass was cancelled: it must not be put back.
    cancelled: bool,
    /// No pass starts or is accepted while set ("Delete all my data").
    halted: bool,
    /// What `halt` took out of the queue, running pass first: kept until the
    /// wipe is known to have worked (`discard_held`) or not (`resume`).
    held: Vec<AiJob>,
}

#[derive(Default)]
pub struct AiQueue {
    inner: Mutex<Inner>,
    /// A job was queued. The worker also polls, so a missed nudge only
    /// delays a pass.
    pub wake: Notify,
    /// The running pass ended: what a transcription waits on when it needs
    /// the same meeting (see [`AiQueue::wait_for_pass_end`]).
    finished: Notify,
    /// What the model has answered in the pass that is running or was put
    /// back; cleared when that pass ends.
    pub answers: PassAnswers,
}

/// The pass the worker is running; ends it when dropped.
pub struct RunningPass<'a> {
    queue: &'a AiQueue,
    cancel: Arc<Notify>,
}

impl RunningPass<'_> {
    /// Completes once the pass has been cancelled (also when that happened
    /// before this was first polled). The worker races it against the pass
    /// and drops the pass's future, which closes its model request.
    pub async fn cancelled(&self) {
        self.cancel.notified().await;
    }

    /// End the pass without finishing it: it goes back to the front of the
    /// queue with its start given back (we stopped it, it didn't fail).
    /// False when it was cancelled meanwhile (or everything is halted, which
    /// holds it already): then it is over, and the caller tidies up.
    pub fn put_back(self) -> bool {
        let mut inner = self.queue.inner.lock().unwrap();
        if inner.cancelled {
            return false;
        }
        let Some((mut job, _)) = inner.running.take() else {
            return false;
        };
        job.attempts = job.attempts.saturating_sub(1);
        // queued again while it ran: one entry per meeting, the fuller kind
        if let Some(at) = inner
            .pending
            .iter()
            .position(|j| j.meeting_id == job.meeting_id)
        {
            let newer = inner.pending.remove(at).expect("just found");
            if newer.kind.rank() > job.kind.rank() {
                job.kind = newer.kind;
            }
        }
        inner.pending.push_front(job);
        true
    }
}

impl Drop for RunningPass<'_> {
    fn drop(&mut self) {
        self.queue.finish();
    }
}

impl AiQueue {
    /// Queue a pass. One entry per meeting: a meeting already waiting keeps
    /// its place, upgraded to the fuller kind. Returns whether it was added
    /// (not when it was there already, or the queue is halted).
    pub fn push(&self, job: AiJob) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.halted {
            return false;
        }
        if let Some(queued) = inner
            .pending
            .iter_mut()
            .find(|j| j.meeting_id == job.meeting_id)
        {
            if job.kind.rank() > queued.kind.rank() {
                queued.kind = job.kind;
            }
            return false;
        }
        inner.pending.push_back(job);
        true
    }

    /// Take the oldest job and mark it running until the guard drops (also
    /// when a panic unwinds through the worker). Counts the attempt: the
    /// returned job (and the snapshot from here on) has `attempts` one higher.
    pub fn next(&self) -> Option<(AiJob, RunningPass<'_>)> {
        let mut inner = self.inner.lock().unwrap();
        if inner.halted {
            return None;
        }
        let mut job = inner.pending.pop_front()?;
        job.attempts = job.attempts.saturating_add(1);
        let cancel = Arc::new(Notify::new());
        inner.running = Some((job.clone(), cancel.clone()));
        inner.cancelled = false;
        Some((
            job,
            RunningPass {
                queue: self,
                cancel,
            },
        ))
    }

    fn finish(&self) {
        self.inner.lock().unwrap().running = None;
        self.finished.notify_one();
    }

    /// Drop a job that hasn't started (its meeting is being deleted,
    /// cancelled or transcribed again). A running pass is not touched.
    pub fn remove_pending(&self, meeting_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.pending.len();
        inner.pending.retain(|j| j.meeting_id != meeting_id);
        inner.pending.len() != before
    }

    /// Stop the pass running for `meeting_id`, if there is one: its meeting is
    /// being transcribed again (the transcript it works on is about to be
    /// replaced) or deleted. The worker drops the pass at its next await.
    /// Returns whether one was running.
    pub fn cancel_running(&self, meeting_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let running = match &inner.running {
            Some((job, cancel)) if job.meeting_id == meeting_id => {
                cancel.notify_one();
                true
            }
            _ => false,
        };
        inner.cancelled |= running;
        running
    }

    /// Stop everything: nothing waiting, nothing new accepted or started, and
    /// the running pass cancelled. The passes it stops are held, not lost: the
    /// one that was running goes back with the attempt it was using given back
    /// (we stopped it, it didn't fail). Undone by [`AiQueue::resume`], or made
    /// final by [`AiQueue::discard_held`]. Halting twice holds what the first
    /// halt held.
    pub fn halt(&self) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.halted {
            inner.halted = true;
            if let Some((job, _)) = &inner.running {
                let mut job = job.clone();
                job.attempts = job.attempts.saturating_sub(1);
                inner.held.push(job);
            }
            let waiting: Vec<AiJob> = inner.pending.drain(..).collect();
            inner.held.extend(waiting);
        }
        if let Some((_, cancel)) = &inner.running {
            cancel.notify_one();
        }
        inner.cancelled = true;
    }

    /// Undo [`AiQueue::halt`] (the wipe was refused or failed): the held
    /// passes are queued again, in their old order, ahead of anything newer.
    pub fn resume(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.halted = false;
        let held = std::mem::take(&mut inner.held);
        for job in held.into_iter().rev() {
            if !inner.pending.iter().any(|j| j.meeting_id == job.meeting_id) {
                inner.pending.push_front(job);
            }
        }
        drop(inner);
        self.wake.notify_one();
    }

    /// The wipe worked: what [`AiQueue::halt`] held belongs to data that is gone.
    pub fn discard_held(&self) {
        self.inner.lock().unwrap().held.clear();
    }

    pub fn is_halted(&self) -> bool {
        self.inner.lock().unwrap().halted
    }

    /// Whether a pass is running (any meeting's).
    pub fn is_busy(&self) -> bool {
        self.inner.lock().unwrap().running.is_some()
    }

    pub fn is_pending(&self, meeting_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.pending.iter().any(|j| j.meeting_id == meeting_id)
    }

    pub fn is_running(&self, meeting_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .running
            .as_ref()
            .is_some_and(|(job, _)| job.meeting_id == meeting_id)
    }

    /// Every pass not yet finished, the running one first: what survives a
    /// restart. Passes a halt is holding count too (a wipe that didn't happen
    /// must not have lost them), once per meeting.
    pub fn snapshot(&self) -> Vec<AiJob> {
        let inner = self.inner.lock().unwrap();
        let mut seen = std::collections::HashSet::new();
        inner
            .running
            .iter()
            .map(|(job, _)| job)
            .chain(inner.pending.iter())
            .chain(inner.held.iter())
            .filter(|job| seen.insert(job.meeting_id.clone()))
            .cloned()
            .collect()
    }

    /// [`AiQueue::snapshot`] for the app quitting: the pass in progress was
    /// interrupted by the quit, which isn't a failure of the pass, so the start
    /// it was counted under is given back. Only a pass that is still running
    /// when the process dies unannounced (a crash) keeps its count.
    pub fn snapshot_for_quit(&self) -> Vec<AiJob> {
        let running = {
            let inner = self.inner.lock().unwrap();
            inner
                .running
                .as_ref()
                .map(|(job, _)| job.meeting_id.clone())
        };
        let mut jobs = self.snapshot();
        if let Some(running) = running {
            if let Some(job) = jobs.iter_mut().find(|j| j.meeting_id == running) {
                job.attempts = job.attempts.saturating_sub(1);
            }
        }
        jobs
    }

    /// Wait until no pass is running for `meeting_id`. A pass reads and
    /// rewrites the meeting's transcript, so a transcription of the same
    /// meeting starts after it, not under it (the scheduler cancels the pass
    /// first, so this is the time the pass takes to wind down). `poll` bounds
    /// a missed wake-up.
    pub async fn wait_for_pass_end(&self, meeting_id: &str, poll: std::time::Duration) {
        while self.is_running(meeting_id) {
            let _ = tokio::time::timeout(poll, self.finished.notified()).await;
        }
    }
}

/// The model's finished answers in the current pass, by request. A pass that
/// is put back and started again asks the same questions in the same order:
/// the ones already answered cost nothing the second time. In memory only,
/// like the rest of a pass's progress: a restart runs it from the beginning.
#[derive(Clone, Default)]
pub struct PassAnswers(Arc<Mutex<HashMap<String, String>>>);

impl PassAnswers {
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    /// `provider`, answering from here what it has answered before.
    pub fn remembering(&self, provider: Box<dyn LLMProvider>) -> Box<dyn LLMProvider> {
        Box::new(Remembering {
            provider,
            answers: self.clone(),
        })
    }

    fn get(&self, key: &str) -> Option<String> {
        self.0.lock().unwrap().get(key).cloned()
    }

    fn put(&self, key: String, answer: String) {
        self.0.lock().unwrap().insert(key, answer);
    }
}

struct Remembering {
    provider: Box<dyn LLMProvider>,
    answers: PassAnswers,
}

impl Remembering {
    /// The request itself, and who is asked: an answer never outlives a
    /// change of model, prompt or transcript.
    fn key(&self, request: &impl Serialize) -> Option<String> {
        let request = serde_json::to_string(request).ok()?;
        Some(format!(
            "{}|{}|{request}",
            self.provider.id(),
            self.provider.model()
        ))
    }
}

#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
impl LLMProvider for Remembering {
    fn id(&self) -> &'static str {
        self.provider.id()
    }
    fn model(&self) -> &str {
        self.provider.model()
    }
    fn is_local(&self) -> bool {
        self.provider.is_local()
    }
    async fn test_connection(&self) -> fly_llm::Result<()> {
        self.provider.test_connection().await
    }

    async fn chat(&self, req: ChatRequest) -> fly_llm::Result<String> {
        let key = self.key(&req);
        if let Some(answer) = key.as_deref().and_then(|k| self.answers.get(k)) {
            return Ok(answer);
        }
        let answer = self.provider.chat(req).await?;
        if let Some(key) = key {
            self.answers.put(key, answer.clone());
        }
        Ok(answer)
    }

    /// Only a reply that ended on its own is kept: one the caller cut short
    /// (a runaway model) or that ran out of tokens is asked for again.
    async fn chat_stream(&self, req: ConverseRequest) -> fly_llm::Result<ChatStream> {
        let key = self.key(&req);
        if let Some(answer) = key.as_deref().and_then(|k| self.answers.get(k)) {
            return Ok(fly_llm::stream::replay(ChatResponse::text_reply(answer)));
        }
        let stream = self.provider.chat_stream(req).await?;
        let (answers, mut key, mut text) = (self.answers.clone(), key, String::new());
        Ok(Box::pin(stream.inspect(move |event| match event {
            Ok(StreamEvent::TextDelta { text: more }) => text.push_str(more),
            Ok(StreamEvent::Done { stop_reason, .. }) if *stop_reason == StopReason::EndTurn => {
                if let Some(key) = key.take() {
                    answers.put(key, std::mem::take(&mut text));
                }
            }
            _ => {}
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, kind: AiJobKind) -> AiJob {
        AiJob::new(id, kind)
    }

    #[test]
    fn jobs_run_oldest_first_one_at_a_time() {
        let q = AiQueue::default();
        assert!(q.push(job("a", AiJobKind::AfterTranscription)));
        assert!(q.push(job("b", AiJobKind::AfterTranscription)));
        let (first, running) = q.next().unwrap();
        assert_eq!(first.meeting_id, "a");
        assert!(q.is_running("a") && !q.is_running("b"));
        assert!(q.is_pending("b"));
        drop(running);
        assert!(!q.is_running("a"));
        let (second, running) = q.next().unwrap();
        assert_eq!(second.meeting_id, "b");
        drop(running);
        assert!(q.next().is_none());
    }

    #[test]
    fn a_meeting_queues_once_and_keeps_the_fuller_kind() {
        let q = AiQueue::default();
        assert!(q.push(job("a", AiJobKind::ExtractOnly)));
        assert!(!q.push(job("a", AiJobKind::ConsentRerun)));
        assert!(!q.push(job("a", AiJobKind::AfterTranscription)));
        // never downgraded
        assert!(!q.push(job("a", AiJobKind::ExtractOnly)));
        let (a, running) = q.next().unwrap();
        assert_eq!(a.kind, AiJobKind::AfterTranscription);
        drop(running);
        assert!(q.push(job("b", AiJobKind::AfterTranscription)));
        assert!(!q.push(job("b", AiJobKind::ConsentRerun)));
        assert_eq!(q.next().unwrap().0.kind, AiJobKind::AfterTranscription);
    }

    #[test]
    fn only_a_job_that_has_not_started_can_be_removed() {
        let q = AiQueue::default();
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::AfterTranscription));
        let _a = q.next().unwrap(); // a is running
        assert!(!q.remove_pending("a"));
        assert!(q.is_running("a"));
        assert!(q.remove_pending("b"));
        assert!(!q.is_pending("b"));
        assert!(!q.remove_pending("b"));
    }

    /// What survives a restart is everything not finished: the pass that was
    /// running (it is run again from the start) and the ones waiting.
    #[test]
    fn the_snapshot_is_the_running_pass_then_the_waiting_ones() {
        let q = AiQueue::default();
        assert!(q.snapshot().is_empty());
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::ExtractOnly));
        q.push(job("c", AiJobKind::ConsentRerun));
        let (_, running) = q.next().unwrap();
        let ids: Vec<_> = q.snapshot().into_iter().map(|j| j.meeting_id).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        drop(running);
        let ids: Vec<_> = q.snapshot().into_iter().map(|j| j.meeting_id).collect();
        assert_eq!(ids, ["b", "c"]);

        // and it round-trips through the settings row
        let json = serde_json::to_string(&q.snapshot()).unwrap();
        assert!(json.contains("extract_only") && json.contains("consent_rerun"));
        let back: Vec<AiJob> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, q.snapshot());
    }

    /// Starting a pass is an attempt, and the saved queue says so from that
    /// moment on: an app that dies inside the pass leaves the count behind.
    /// A row saved before the count existed reads as no attempts.
    #[test]
    fn a_started_pass_counts_an_attempt_in_the_snapshot() {
        let q = AiQueue::default();
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::AfterTranscription));
        assert_eq!(q.snapshot()[0].attempts, 0);
        let (started, running) = q.next().unwrap();
        assert_eq!(started.attempts, 1);
        let saved = q.snapshot();
        assert_eq!((saved[0].attempts, saved[1].attempts), (1, 0));
        drop(running);

        // a requeued entry keeps what it had
        q.push(AiJob {
            attempts: 1,
            ..job("c", AiJobKind::AfterTranscription)
        });
        let _ = q.next().unwrap(); // b
        assert_eq!(q.next().unwrap().0.attempts, 2);

        let old: Vec<AiJob> =
            serde_json::from_str(r#"[{"meeting_id":"x","kind":"after_transcription"}]"#).unwrap();
        assert_eq!(old[0].attempts, 0);
    }

    #[tokio::test]
    async fn waiting_for_a_pass_ends_when_it_finishes() {
        let q = std::sync::Arc::new(AiQueue::default());
        // nothing running: returns at once
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            q.wait_for_pass_end("a", std::time::Duration::from_secs(30)),
        )
        .await
        .expect("no pass running");

        q.push(job("a", AiJobKind::AfterTranscription));
        let (_, running) = q.next().unwrap();
        let waiter = {
            let q = q.clone();
            tokio::spawn(async move {
                q.wait_for_pass_end("a", std::time::Duration::from_secs(30))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "pass still running");
        // another meeting's pass is none of its business
        assert!(!q.is_running("b"));
        drop(running);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("woken by finish, not by the 30 s poll")
            .unwrap();
    }

    /// Only the pass running for that meeting is stopped; the stop is kept
    /// for a pass that hasn't reached its next await yet.
    #[tokio::test]
    async fn cancelling_stops_only_the_running_pass_of_that_meeting() {
        let q = AiQueue::default();
        assert!(!q.cancel_running("a"), "nothing running");
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::AfterTranscription));
        let (_, running) = q.next().unwrap();

        assert!(!q.cancel_running("b"), "b is only waiting");
        let still_going =
            tokio::time::timeout(std::time::Duration::from_millis(50), running.cancelled()).await;
        assert!(still_going.is_err(), "not cancelled by b's request");

        // cancelled before the worker looks: it still hears of it
        assert!(q.cancel_running("a"));
        tokio::time::timeout(std::time::Duration::from_secs(2), running.cancelled())
            .await
            .expect("cancelled");
        drop(running);

        // and the next pass starts clean
        let (_, next) = q.next().unwrap();
        let fresh =
            tokio::time::timeout(std::time::Duration::from_millis(50), next.cancelled()).await;
        assert!(fresh.is_err(), "the earlier cancel doesn't carry over");
    }

    /// "Delete all my data": nothing waits, nothing new is accepted, the
    /// running pass is told to stop. What it stopped is held: a wipe that
    /// didn't happen (`resume`) gets every pass back, in order, with the
    /// running one's attempt given back; one that did (`discard_held`) lets
    /// them go.
    #[tokio::test]
    async fn halting_holds_the_passes_and_refuses_new_ones_until_resumed() {
        let q = AiQueue::default();
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::ConsentRerun));
        q.push(job("c", AiJobKind::ExtractOnly));
        let (_, running) = q.next().unwrap(); // a, attempt 1
        assert!(q.is_busy());

        q.halt();
        assert!(q.is_halted());
        assert!(!q.is_pending("b"), "waiting passes leave the queue");
        tokio::time::timeout(std::time::Duration::from_secs(2), running.cancelled())
            .await
            .expect("the running pass is told to stop");
        drop(running);
        assert!(!q.is_busy());
        assert!(!q.push(job("d", AiJobKind::AfterTranscription)), "refused");
        assert!(q.next().is_none());
        // nothing is lost from what a restart would recover
        let held: Vec<_> = q.snapshot().into_iter().map(|j| j.meeting_id).collect();
        assert_eq!(held, ["a", "b", "c"]);

        q.resume();
        assert!(!q.is_halted());
        let (again, _running) = q.next().unwrap();
        assert_eq!(again.meeting_id, "a", "the stopped pass is first again");
        assert_eq!(again.attempts, 1, "its stopped attempt was given back");
        let ids: Vec<_> = q.snapshot().into_iter().map(|j| j.meeting_id).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(q.push(job("d", AiJobKind::AfterTranscription)));
    }

    #[test]
    fn a_wipe_that_happened_lets_the_held_passes_go() {
        let q = AiQueue::default();
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::AfterTranscription));
        q.halt();
        q.halt(); // a second halt holds nothing twice
        assert_eq!(q.snapshot().len(), 2);
        q.discard_held();
        assert!(q.snapshot().is_empty());
        q.resume();
        assert!(q.next().is_none(), "nothing comes back");
        assert!(q.push(job("c", AiJobKind::AfterTranscription)));
    }

    /// A quit is not a crash: the saved queue gives back the start of the pass
    /// the quit interrupted, and only that one.
    #[test]
    fn a_quit_gives_back_the_running_passes_attempt_but_a_crash_does_not() {
        let q = AiQueue::default();
        q.push(AiJob {
            attempts: 1,
            ..job("waiting-after-a-crash", AiJobKind::AfterTranscription)
        });
        q.push(job("a", AiJobKind::AfterTranscription));
        let (_, running) = q.next().unwrap(); // waiting-after-a-crash: attempt 2
        assert_eq!(q.snapshot()[0].attempts, 2, "what a crash would leave");
        let quit = q.snapshot_for_quit();
        assert_eq!(quit[0].meeting_id, "waiting-after-a-crash");
        assert_eq!(quit[0].attempts, 1, "the quit's start is given back");
        assert_eq!(quit[1].attempts, 0, "a waiting pass is untouched");
        drop(running);
        // nothing running: nothing to give back
        assert_eq!(q.snapshot_for_quit()[0].attempts, 0);
    }

    #[test]
    fn a_pass_put_back_goes_first_with_its_start_given_back() {
        let q = AiQueue::default();
        q.push(job("a", AiJobKind::AfterTranscription));
        q.push(job("b", AiJobKind::AfterTranscription));
        let (_, running) = q.next().unwrap();
        assert!(running.put_back());
        assert!(!q.is_busy());
        let (again, running) = q.next().unwrap();
        assert_eq!((again.meeting_id.as_str(), again.attempts), ("a", 1));
        // queued again meanwhile: still one entry, the fuller kind
        q.push(job("a", AiJobKind::ExtractOnly));
        assert!(running.put_back());
        let ids: Vec<_> = q.snapshot().into_iter().map(|j| j.meeting_id).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(q.snapshot()[0].kind, AiJobKind::AfterTranscription);
    }

    /// Its meeting is being deleted or transcribed again, or everything is
    /// being erased: a pass interrupted at that moment must not come back.
    #[test]
    fn a_cancelled_pass_is_not_put_back() {
        let q = AiQueue::default();
        q.push(job("a", AiJobKind::AfterTranscription));
        let (_, running) = q.next().unwrap();
        assert!(q.cancel_running("a"));
        assert!(!running.put_back());
        assert!(q.snapshot().is_empty());

        q.push(job("b", AiJobKind::AfterTranscription));
        let (_, running) = q.next().unwrap();
        q.halt();
        assert!(!running.put_back());
        q.resume();
        let held: Vec<_> = q.snapshot();
        assert_eq!(held.len(), 1, "a halt holds it, once");
        assert_eq!(held[0].attempts, 0);
    }

    /// Counts what reaches the model; streams its answer in two pieces and
    /// ends it with `stop`.
    struct Counting(Arc<std::sync::atomic::AtomicUsize>, StopReason);

    #[allow(clippy::double_must_use)]
    #[async_trait::async_trait]
    impl LLMProvider for Counting {
        fn id(&self) -> &'static str {
            "ollama"
        }
        fn model(&self) -> &str {
            "m"
        }
        fn is_local(&self) -> bool {
            true
        }
        async fn test_connection(&self) -> fly_llm::Result<()> {
            Ok(())
        }
        async fn chat(&self, _: ChatRequest) -> fly_llm::Result<String> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(format!("answer {n}"))
        }
        async fn chat_stream(&self, _: ConverseRequest) -> fly_llm::Result<ChatStream> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let events = vec![
                StreamEvent::TextDelta {
                    text: "answer ".into(),
                },
                StreamEvent::TextDelta {
                    text: n.to_string(),
                },
                StreamEvent::Done {
                    stop_reason: self.1,
                    usage: Default::default(),
                },
            ];
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    async fn streamed(p: &dyn LLMProvider, ask: &str) -> String {
        let mut stream = p
            .chat_stream(ConverseRequest::from(chat_request(ask)))
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let StreamEvent::TextDelta { text: more } = event.unwrap() {
                text.push_str(&more);
            }
        }
        text
    }

    fn chat_request(ask: &str) -> ChatRequest {
        ChatRequest {
            messages: vec![fly_llm::ChatMessage::user(ask)],
            ..Default::default()
        }
    }

    /// Resuming a pass: the batches the model finished are answered from
    /// memory, the rest are asked; a new pass starts with nothing.
    #[tokio::test]
    async fn finished_answers_are_not_asked_for_twice() {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let q = AiQueue::default();
        let provider = |stop| {
            q.answers
                .remembering(Box::new(Counting(asked.clone(), stop)))
        };
        let first = provider(StopReason::EndTurn);
        assert_eq!(first.chat(chat_request("one")).await.unwrap(), "answer 0");
        assert_eq!(streamed(first.as_ref(), "two").await, "answer 1");
        // the pass was put back and started again
        let again = provider(StopReason::EndTurn);
        assert_eq!(again.chat(chat_request("one")).await.unwrap(), "answer 0");
        assert_eq!(streamed(again.as_ref(), "two").await, "answer 1");
        assert_eq!(again.chat(chat_request("three")).await.unwrap(), "answer 2");
        q.answers.clear();
        assert_eq!(again.chat(chat_request("one")).await.unwrap(), "answer 3");
    }

    /// A reply cut short is no answer: the batch is asked again.
    #[tokio::test]
    async fn an_unfinished_reply_is_not_kept() {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let q = AiQueue::default();
        let cut = q
            .answers
            .remembering(Box::new(Counting(asked.clone(), StopReason::MaxTokens)));
        assert_eq!(streamed(cut.as_ref(), "x").await, "answer 0");
        assert_eq!(streamed(cut.as_ref(), "x").await, "answer 1");
        let dropped = q
            .answers
            .remembering(Box::new(Counting(asked.clone(), StopReason::EndTurn)));
        let mut stream = dropped
            .chat_stream(ConverseRequest::from(chat_request("y")))
            .await
            .unwrap();
        stream.next().await;
        drop(stream);
        assert_eq!(streamed(dropped.as_ref(), "y").await, "answer 3");
    }
}
