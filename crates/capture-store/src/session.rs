//! Holding a store open for writing, and authoring into it.
//!
//! Lives here rather than in a binary because there are two of them — the
//! command line and the overlay — and they must write identically. A capture
//! made by the chord and a capture made by `capture +` differ in how the text
//! arrives and in nothing else; two implementations of that would drift, and
//! the drift would be in the one path this system exists to make reliable.
//!
//! # One place where impurity enters
//!
//! Below this, nothing reads a clock or draws entropy: `capture-core` cannot name
//! either, and `capture-store` takes them as arguments. Here is where the values
//! are actually produced — the wall clock, the capture nonce, the time zone —
//! and there is exactly one function that does it, so "what did this event
//! observe about the world" has a single answer.
//!
//! # The sequence number comes from the log, not the watermark
//!
//! The watermark records how far this device has written, and is deliberately
//! written *after* the event commits. So it can lag: a crash between the two
//! leaves it one behind. Reading it to choose the next sequence number would
//! then reuse a number that is already taken.
//!
//! The log knows. `heads` is updated inside the same transaction as the row, so
//! it is never ahead of what exists and never behind it. The watermark's job is
//! to detect a *restore* — a store that has moved backwards relative to what
//! this device remembers writing — and that job needs it to be allowed to lag.

use crate::{
    Error, Identity, Result, StorePaths, ambient, drain, entropy, incremental,
    lock::{self, Writer},
    log::Log,
    ops::Ops,
    projection::{self, Store},
    spool, store,
};
use capture_core::{
    body::CaptureBody,
    envelope::Envelope,
    event::{ENVELOPE_VERSION, Header, Kind},
    hlc::HlcState,
    id::BodyHash,
};
use ed25519_dalek::Signer;

/// An open store this process is entitled to write to.
pub struct Session {
    pub paths: StorePaths,
    pub identity: Identity,
    pub log: Log,
    pub state: Store,
    clock: HlcState,
    /// What the store looked like when it was opened.
    pub startup: crate::startup::State,
    /// How many captures the opening sweep read.
    ///
    /// Recorded because opening already does the work and the count was being
    /// thrown away. [`crate::promote::settle`] needs to report it, and sweeping
    /// a second time to find out would read everything twice and then report
    /// nothing — the first pass having already dealt with it all.
    ///
    /// Captures *read*, not promotions written: most captures are ordinary
    /// notes that promote to nothing, and this has to agree with what
    /// `unread_count` calls outstanding.
    pub read_at_open: usize,
    /// Held for as long as the session is. Dropping it releases the store.
    _writer: Writer,
    /// A fixed moment to act as of, where one was given.
    ///
    /// `None` reads the real clock on every use, which is what every
    /// production caller gets and is byte-for-byte the previous behaviour.
    /// `Some` freezes it, which is the only way to test anything whose
    /// trigger is a deadline — a redaction does not execute until its
    /// cancellation window has passed, and the window is drained by the
    /// *store's* clock at open (§8.7, "startup is the floor"), where the
    /// command line's `CAPTURE_NOW_MS` cannot reach.
    at: Option<u64>,
    /// The agent this session signs as, when it is not the device
    /// (`StorePaths::acting`). Checked against the roster at open.
    agent: Option<crate::agents::AgentKey>,
}

/// What a pairing learned about the device being admitted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Admitted {
    /// The signing key membership is keyed by (§5.3).
    pub pubkey: [u8; 32],
    /// The incarnation whose origin is admitted with it.
    pub incarnation: [u8; 16],
    /// The X25519 key a session is opened against.
    pub noise: [u8; 32],
}

impl Session {
    /// Open a store for writing a capture, and nothing else.
    ///
    /// Identical to [`Session::open`] except that it does not read anything.
    ///
    /// The distinction is the whole of §3.1's promise. Parsing is a sweep over
    /// what is already stored, and a sweep can touch two hundred notes; putting
    /// it on the path a capture takes would mean every `capture +` waited for it,
    /// which is the one thing the design will not spend. A capture is the one
    /// operation that gets a store to itself.
    pub fn open_for_capture(paths: StorePaths) -> Result<Session> {
        Session::start(paths, false, None)
    }

    /// Open a store for writing.
    ///
    /// Fails rather than waiting when another process holds the store. In a
    /// finished system a non-writer hands its work to the writer over a socket;
    /// until that exists, saying plainly who has it is better than blocking on
    /// something that may be a long-running overlay rather than a passing
    /// command.
    pub fn open(paths: StorePaths) -> Result<Session> {
        Session::start(paths, true, None)
    }

    /// Open a store that acts as of a given moment.
    ///
    /// Everything this session then stamps, folds and drains uses `now`
    /// instead of the clock. [`Session::open`] is unchanged and still reads
    /// the real one each time, so nothing in production behaves differently
    /// for this existing.
    ///
    /// It exists because the deadline work runs *during* open — §8.7 makes
    /// process startup the floor, precisely so there is no timer unit that can
    /// be silently not running — and so a caller cannot move time by any means
    /// available after the session exists. A redaction whose window has not
    /// passed is indistinguishable from content still on disk, which is the one
    /// outcome §1.1 exists to prevent and therefore the one a test has to be
    /// able to reach.
    pub fn open_at(paths: StorePaths, now: u64) -> Result<Session> {
        Session::start(paths, true, Some(now))
    }

    /// The moment this session acts as of.
    ///
    /// One reader, so a frozen session cannot be frozen for some of its work
    /// and live for the rest — which would be worse than not freezing it, in
    /// the way a clock that is right twice a day is worse than a stopped one.
    pub(crate) fn now(&self) -> u64 {
        self.at.unwrap_or_else(now_ms)
    }

    fn start(paths: StorePaths, catch_up: bool, at: Option<u64>) -> Result<Session> {
        let identity = store::open(&paths)?;
        let lock_path = paths.root.join("writer.lock");
        let Some(writer) = Writer::acquire(&lock_path, "cli")? else {
            let who = lock::holder(&lock_path).unwrap_or_else(|| "another process".into());
            return Err(Error::Usage(format!("the store is being written by {who}")));
        };

        let log = Log::open(&paths.events)?;
        let agent = match &paths.acting {
            Some(name) => Some(crate::agents::signer(&paths, name, &log)?),
            None => None,
        };
        let generation = Ops::open(&paths.ops)?.generation()?;
        let projection_store = Store::open(&projection::generation_path(&paths.state, generation))?;

        // Resume the clock. Not doing so is how a device issues a timestamp it
        // has already used: a fresh clock starts at zero, and the first event
        // after a restart would sort before everything written before it.
        let w = identity.watermark();
        let clock = HlcState::restore(w.hlc_wall, w.hlc_counter);

        // What the two records say about each other. Directional: the event
        // commits before the watermark is written, so the watermark lagging is
        // an ordinary crash and the watermark leading means the store has lost
        // events this device already handed positions to.
        let log_head = log
            .heads()?
            .get(&dev_hex(&identity.dev()))
            .copied()
            .unwrap_or(0);
        let state = crate::startup::detect(true, log.count()? > 0, w.highest_seq, log_head);
        if let Some(m) = state.message() {
            tracing::warn!("{m}");
        }

        let mut s = Session {
            paths,
            identity,
            log,
            state: projection_store,
            clock,
            startup: state,
            read_at_open: 0,
            _writer: writer,
            at,
            // Attached once the opening work is done, below. Everything a
            // store does on opening — reading captures, destroying what is
            // due, ringing — is the device's work, whoever opened it.
            agent: None,
        };

        // A store that went backwards gets a fresh origin before anything is
        // written. The alternative is handing out sequence numbers that other
        // replicas already hold, which loses both events and reports nothing.
        if s.startup.needs_new_origin() {
            let dev = s.reincarnate()?;
            tracing::warn!(origin = ?dev.short(), "started a new origin");
            s.startup = crate::startup::State::Normal;
        }

        // Anything a previous run left halfway through destroying, finished
        // before anything else looks at the store. An interrupted purge is
        // invisible in the log — the redaction event reads the same before and
        // after — so this is the only thing that notices.
        let blobs_dir = s.paths.blobs.clone();
        match crate::purge::resume(
            &mut s.log,
            &mut s.state,
            &Ops::open(&s.paths.ops)?,
            &blobs_dir,
            at.unwrap_or_else(now_ms),
        ) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(n, "finished purges interrupted by an earlier run"),
            Err(e) => tracing::error!(%e, "could not finish an interrupted purge"),
        }

        // A projection whose shape predates this build.
        //
        // §8.8 makes the projection derived and nothing in it authoritative,
        // which is what allows the entire migration strategy to be "throw it
        // away and compute it again" — no migration code, and none ever
        // accumulates. What was missing was anything that *noticed*:
        // `is_stale` existed and was called only by its own tests, so a schema
        // change left every existing store on the old shape until somebody
        // happened to run `capture rebuild` by hand.
        //
        // Here rather than at every open, because it costs a full fold and only
        // ever fires once per upgrade.
        // Two different questions, and only the first was ever asked.
        //
        // `is_stale` asks whether the projection has the shape this build
        // expects. `behind` asks whether it holds what the log holds — which
        // comes apart on a sync round that drops after ingesting, on a
        // projection that was deleted (§8.8 says that is safe, and it is only
        // safe because of this), and on a kill between the append and the
        // fold. In every one of those the events are committed, the log's
        // heads have moved, anti-entropy will never re-offer them, and no
        // surface shows them. Nothing said anything.
        let needs_rebuild = catch_up
            && (s.state.is_stale().unwrap_or(false)
                || s.log
                    .heads()
                    .ok()
                    .map(|h| s.state.behind(&h).unwrap_or(false))
                    .unwrap_or(false));

        if needs_rebuild {
            match s.rebuild_projection() {
                Ok(g) => tracing::info!(
                    generation = g,
                    "projection rebuilt to catch up with the log"
                ),
                Err(e) => tracing::warn!(%e, "the projection could not be rebuilt"),
            }
        }

        // The generations a rebuild left behind.
        //
        // A rebuild writes beside the current generation and moves the pointer
        // afterwards — never renaming over an open database, because readers
        // keep the file they already opened. That is right, and nothing ever
        // came back for the file it replaced: `discard_generation` was written
        // to do it and was called by nothing, so every projection this store
        // had ever built was still on disk. §1.3 makes rebuild-not-migrate the
        // whole migration strategy, so that is one full copy of the archive's
        // derived state per schema version, for ever, on every device.
        //
        // The current one and one spare are kept. A reader resolves the pointer
        // and opens the file as two steps — §8.8 will not let it hold the
        // writer lock across them — so deleting the moment something is
        // superseded turns that gap into a failed read. Keeping a spare means a
        // read would have to be delayed across two full re-folds to be caught.
        //
        // Not fatal. A generation that cannot be removed is disk to reclaim
        // next time, not a reason to refuse a store that is otherwise fine.
        if let Ok(generation) = Ops::open(&s.paths.ops).and_then(|o| o.generation()) {
            match crate::projection::discard_superseded(&s.paths.state, generation) {
                Ok(0) => {}
                Ok(n) => tracing::info!(n, "removed superseded projection generation(s)"),
                Err(e) => tracing::warn!(%e, "a superseded generation could not be removed"),
            }
        }

        // Read anything nothing has read yet, or that an older grammar read.
        //
        // Every startup except a capture's. §3.1 puts parsing after the commit
        // and the gesture must never wait for it, so the one path that must stay
        // fast opts out and every other one catches the store up.
        if catch_up {
            // `read_at_open` is set by the sweep itself — captures read, which
            // is a different number from the promotions logged here and must
            // not be overwritten with it.
            match crate::promote::sweep(&mut s) {
                Ok(0) => {}
                Ok(n) => tracing::info!(promoted = n, "notes read at startup"),
                Err(e) => tracing::warn!(%e, "notes could not be read"),
            }
        }

        // Deadlines that have arrived. Every process startup is the floor: no
        // daemon, no timer unit, and therefore nothing that can be silently not
        // running while redactions sit undestroyed.
        match s.drain_due() {
            Ok(d) if d.any() => {
                tracing::info!(destroyed = d.destroyed, "overdue work completed at startup")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(%e, "due work could not be processed"),
        }

        // Moments a capture named, on the same floor as the deadlines above.
        //
        // §2.4.1 rates a missed nudge as the failure that matters, and a
        // scheduler of its own would be a second thing that can be silently
        // not running — producing exactly the failure the single queue exists
        // to prevent: alerts that never arrive while every surface reports
        // them scheduled.
        //
        // Deliberately after the sweep above, which is what turns a capture
        // into the promotion that carries a time. Before it, a thing captured
        // moments ago would not yet be alertable and this would find nothing.
        if catch_up {
            match s.deliver_alerts() {
                Ok(0) => {}
                Ok(n) => tracing::info!(n, "alerts delivered at startup"),
                Err(e) => tracing::warn!(%e, "alerts could not be delivered"),
            }
        }

        // Startup is one of the two moments the store is known to be writable.
        // Anything the spool is holding goes in now, before whatever this
        // process was actually opened to do.
        match s.drain_spool() {
            Ok(0) => {}
            Ok(n) => tracing::info!(n, "spooled captures committed"),
            // The store is writable enough to have opened and not enough to
            // drain. Whatever this process was for may still work, and the
            // spool keeps everything until it does.
            Err(e) => tracing::warn!(%e, "spool could not be drained"),
        }
        s.agent = agent;
        Ok(s)
    }

    /// Commit a prepared capture body.
    ///
    /// Takes the encoded body rather than the text because the body must be
    /// built *before* the store is opened. Opening can fail — that is much of
    /// what the spool is for — and a body that only exists after a successful
    /// open cannot be spooled when the open is what failed.
    pub fn capture(&mut self, body: &[u8]) -> Result<Captured> {
        let id = self.append_capture(body)?;

        // One of the two moments the store is known to be writable. A disk
        // recovering is invisible to a clock and obvious here.
        if let Err(e) = self.drain_spool() {
            tracing::warn!(%e, "spool could not be drained after a capture");
        }

        let slug = self
            .state
            .slug_of(&id)?
            .ok_or_else(|| Error::Integrity("a stored capture produced no note".into()))?;
        Ok(Captured { slug })
    }

    fn append_capture(&mut self, body: &[u8]) -> Result<capture_core::EventId> {
        let e = self.author(Kind::CAPTURE, None, None, body.to_vec())?;
        let id = e.header.id();
        self.commit(&[e])?;
        Ok(id)
    }

    /// Move anything waiting in the spool into the log.
    ///
    /// Event-driven, never scheduled. A timer retrying against a still-full
    /// disk is pure waste, and the moment a disk recovers is invisible to a
    /// clock — but it is exactly visible to the next append that succeeds. So
    /// this runs at startup and after each successful write, which are the two
    /// moments the store is known to be working.
    pub fn drain_spool(&mut self) -> Result<usize> {
        if !spool::in_use(&self.paths.spool)? {
            return Ok(0);
        }
        let mut authored: Vec<capture_core::envelope::Envelope> = Vec::new();
        let paths = self.paths.clone();

        // The position to write at is worked out once and then carried forward.
        // Re-reading the log inside the loop is not possible — the drain holds
        // it — and would be wrong anyway: appending in order means the next
        // position is simply the last one plus one.
        let dev = self.identity.dev();
        let mut seq = next_seq(&self.log, &dev)?;
        let mut tip = chain_tip(&self.log, &dev)?;

        // Taken before the fields are split up: `self.now()` borrows all of
        // `self`, and the closure below holds three of its fields mutably.
        let moment = self.now();
        let done = {
            let identity = &mut self.identity;
            let clock = &mut self.clock;
            let log = &mut self.log;
            drain::drain(&paths.spool, log, |payload| {
                let hlc = clock.issue(moment, dev);
                let header = Header {
                    v: ENVELOPE_VERSION,
                    dev,
                    seq,
                    hlc,
                    kind: Kind::CAPTURE,
                    tgt: None,
                    prev: None,
                    occ: None,
                    chain: tip,
                    bhash: BodyHash::of(payload),
                };
                let sig = identity.signing().sign(&header.id().0).to_bytes();
                let e = Envelope {
                    header,
                    body: Some(payload.to_vec()),
                    sig,
                };
                // A record the log already holds is skipped by the drain
                // without being authored, so advancing here — inside the
                // closure — keeps the numbering aligned with what is actually
                // appended.
                seq += 1;
                tip = Some(e.header.id());
                authored.push(e.clone());
                Ok(e)
            })?
        };

        if !authored.is_empty() {
            let moment = self.now();
            incremental::apply(&mut self.state, &self.log, &authored, moment as i64)?;
            // How far this generation has folded, so `behind` can tell a
            // projection that is current from one that merely has the right
            // shape. `rebuild` has always recorded this; the incremental path
            // never did, which left the comparison correct only immediately
            // after a full rebuild.
            crate::projection::note_folded(&self.state, &authored)?;
            if let Some(last) = authored.last() {
                let (wall, counter) = self.clock.persist();
                self.identity
                    .advance(&self.paths, last.header.seq, wall, counter)?;
            }
        }

        // Everything the spool held is in the log now. Whether any of it is in
        // the projection is a different question, and for one ordinary case the
        // answer was permanently no.
        //
        // A capture can fail *after* `log.append` has committed — the body is in
        // the log, the error is real, and `commit_body` spools the payload and
        // reports "Saved." The next drain finds `holds_body` true, counts the
        // record as already held and skips it without authoring anything. So
        // `authored` is empty, nothing above folds, the spool is cleared, and
        // the capture exists in the log and in no reader's view. It is a note
        // somebody wrote, was told was saved, and cannot find.
        //
        // The same gap opens when `append` fails partway down the records: the
        // ones before it are committed and the early return skips the fold, and
        // on the retry they take the already-held path too.
        //
        // Asked as the general question rather than patched per case, because
        // the general question is already answered correctly and cheaply — a
        // per-origin comparison of the log's heads against how far the
        // projection has folded. When they agree this costs one query.
        if let Ok(heads) = self.log.heads()
            && self.state.behind(&heads).unwrap_or(false)
        {
            match self.rebuild_projection() {
                Ok(g) => {
                    tracing::info!(generation = g, "projection rebuilt after a drain")
                }
                Err(e) => tracing::warn!(%e, "the projection could not be rebuilt after a drain"),
            }
        }

        Ok(done.committed)
    }

    /// Mint a new origin and claim it, returning the new origin's identity.
    ///
    /// Called after a restore, before anything local is written. Reusing the
    /// old origin would mean reusing sequence numbers that peers already hold,
    /// which loses events in both directions and reports nothing.
    ///
    /// The claim is authored first and appended first, so there is no window in
    /// which events exist under an origin no key is bound to.
    pub fn reincarnate(&mut self) -> Result<capture_core::Dev> {
        self.identity.reincarnate(&self.paths)?;

        let nonce = entropy::nonce()?;
        let moment = self.now();
        let claim = crate::genesis::origin_claim(
            self.identity.signing(),
            &self.identity.incarnation(),
            &mut self.clock,
            moment,
            nonce,
            self.identity.noise_public(),
        )?;
        self.log.append(&claim)?;

        let (wall, counter) = self.clock.persist();
        self.identity
            .advance(&self.paths, claim.header.seq, wall, counter)?;
        Ok(self.identity.dev())
    }

    /// Throw the projection away and compute it again from the log.
    ///
    /// Written beside the current generation, with the pointer moved afterwards
    /// — never renamed over an open database, because readers keep the file
    /// they already opened and SQLite's sidecars are named from the path.
    pub fn rebuild_projection(&mut self) -> Result<u64> {
        let events = self.log.all()?;
        let ops = Ops::open(&self.paths.ops)?;
        let current = ops.generation()?;

        let next = crate::projection::rebuild(
            &self.paths.state,
            &events,
            // What the log is refusing to use. `events` cannot carry them:
            // `Log::all` excludes anything set aside by definition, which
            // is why a rebuild used to produce a projection that reported
            // none.
            &self.log.aside_rows()?,
            current,
            self.now() as i64,
        )?;
        ops.set_generation(next)?;

        self.state = Store::open(&projection::generation_path(&self.paths.state, next))?;
        Ok(next)
    }

    /// Say whatever has come due and may be said now.
    ///
    /// Returns how many were delivered. Subject to the budget of §2.6 —
    /// anything held for quiet hours or a batch is left undelivered and stays
    /// due, so the next startup or tick finds it again.
    ///
    /// The clock is read here rather than passed in, which is the one place
    /// this crate does so and is why it lives on `Session` rather than in a
    /// module of pure functions. Delivering is not folding: it is an effect on
    /// the world at the moment it happens, and the moment is the input.
    pub fn deliver_alerts(&mut self) -> Result<usize> {
        #[allow(
            clippy::disallowed_methods,
            clippy::disallowed_types,
            reason = "delivering is an effect at a moment; the moment is its input"
        )]
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        // Whether this device is the one that speaks (§2.4.1).
        //
        // Nothing asked before. The setting existed, `capture status` printed
        // it, and no delivery path consulted it — so with two devices paired
        // every moment was announced on both, and the control offered for
        // exactly that did nothing when somebody used it.
        //
        // Before the work rather than after: asking what is due has no effect,
        // but it is the whole cost of this path, and a device that is not going
        // to say anything has no reason to pay it.
        if !crate::notifier::speaks_here(
            &self.paths,
            &self.state,
            self.identity.public().as_bytes(),
            now.max(0) as u64,
        )? {
            return Ok(0);
        }

        let zone_name = crate::notifier::local_zone();
        let Some(zone) = capture_time::Zone::new(&zone_name) else {
            return Ok(0);
        };
        let hour = capture_time::civil_clock(now, zone).0;

        let ops = crate::ops::Ops::open(&self.paths.ops)?;
        let due = self
            .state
            .due_by_at(now, now, &zone_name, crate::here::get(&ops)?)?;
        let mut said = 0;

        for d in due {
            if ops.alerted(&d.tgt.0, d.occ, d.at)? {
                continue;
            }
            // How late it is decides whether it is still urgent. A moment
            // long past is a note about something that happened, not an
            // alarm, and seven of those arriving at once is what the backlog
            // case looked like before this was passed in.
            let late_by = now.saturating_sub(d.at);
            if crate::notifier::deliver_late(hour, d.timed, false, late_by)
                != crate::notifier::Delivery::Now
            {
                continue;
            }

            // Late is said rather than hidden. A machine switched off through
            // an afternoon should say the afternoon happened rather than
            // presenting a moment from three hours ago as if it were now.
            let late = late_by > 5 * 60 * 1000;
            let text = if late {
                format!("{} (was due earlier)", d.text)
            } else {
                d.text.clone()
            };
            // Marked only if it was actually said. See `notify`: a delivery
            // recorded but not made spends the moment, and delivery happens
            // once.
            if crate::notifier::notify("capture", &text) {
                ops.mark_alerted(&d.tgt.0, d.occ, d.at, now.max(0) as u64)?;
                said += 1;
            }
        }

        Ok(said)
    }

    /// Carry out whatever has become due.
    ///
    /// Returns what it did, so `capture status` can report when this last ran —
    /// without that, a long-dead overlay means redactions sitting undestroyed
    /// while every surface reports them complete.
    pub fn drain_due(&mut self) -> Result<crate::due::Drained> {
        self.drain_due_at(self.now())
    }

    /// How much this redaction's origin named around the time it did, if that
    /// is over the ceiling.
    ///
    /// `None` means proceed. `Some(already)` is how many targets the origin had
    /// already named inside the window, which is what a surface reports.
    ///
    /// A redaction whose event cannot be found is not held: it is queued, so it
    /// was folded, and refusing to destroy something because its own event has
    /// gone missing would turn a damaged log into a stuck one.
    fn over_ceiling(&self, redact: &capture_core::EventId) -> Result<Option<usize>> {
        let Some(e) = self.log.by_id(redact)? else {
            return Ok(None);
        };
        let targets = e
            .body
            .as_ref()
            .and_then(|b| minicbor::decode::<capture_core::body::RedactBody>(b).ok())
            .map(|b| b.targets.len().max(1))
            .unwrap_or(1);

        // Only what this origin issued *before* this one.
        //
        // §1.1 holds "further" redactions beyond the bound, which means the
        // ones that fit proceed and the rest wait. Counting every redaction in
        // the window regardless of order makes the check order-independent, so
        // with 266 of them each sees the other 265 and *all* are held — no
        // first 256, and a bulk clear-out that is one over the line stops
        // completely rather than stopping where the line is. That is what the
        // first version did, and the test caught it.
        //
        // `(at, seq)` is a total order within one origin, so every replica
        // picks the same ones to hold.
        let before: Vec<crate::ratelimit::Issued> = self
            .log
            .redactions_by(&e.header.dev)?
            .into_iter()
            .filter(|r| (r.at, r.seq) < (e.header.hlc.wall, e.header.seq))
            .map(|r| (r.at, r.targets))
            .collect();

        match crate::ratelimit::check(&before, targets, e.header.hlc.wall) {
            crate::ratelimit::Verdict::Hold { already } => Ok(Some(already)),
            crate::ratelimit::Verdict::Proceed => Ok(None),
        }
    }

    /// Drain as of a given moment.
    ///
    /// The clock is a parameter for the same reason `store::create` takes one:
    /// a redaction does not execute until its cancellation window has passed,
    /// and a test that could not move time could only ever assert that the
    /// destruction was *queued* — which is indistinguishable from the content
    /// still being on disk, and is the one outcome the feature exists to
    /// prevent.
    pub fn drain_due_at(&mut self, now: u64) -> Result<crate::due::Drained> {
        let ops = Ops::open(&self.paths.ops)?;
        let mut done = crate::due::Drained::default();

        for work in crate::due::due(&self.state.redact_queue()?, now) {
            match work {
                crate::due::Work::Destroy { redact, target } => {
                    // The ceiling, asked about the origin that issued this and
                    // measured around *its* timestamp rather than the clock
                    // now.
                    //
                    // Both halves used to be wrong. The history came from a
                    // projection table redactions never reach, so it was always
                    // empty and the ceiling never once fired — 400 redactions
                    // in a minute produced a history of zero rows and a verdict
                    // of Proceed. And the window was measured from the drain,
                    // so a runaway's thousand redactions arriving after a month
                    // offline would each score nothing and all proceed, which
                    // is the receiving-replica case §1.1 says the bound is for.
                    //
                    // A rate is a fact about when things were issued. Measuring
                    // it that way also makes two replicas draining the same
                    // batch at different moments reach the same verdict, which
                    // a receiver-enforced bound needs.
                    if !ops.redaction_released(&redact)?
                        && let Some(held) = self.over_ceiling(&redact)?
                    {
                        tracing::warn!(
                            already = held,
                            "redaction held: this origin named a great deal within an hour"
                        );
                        ops.hold_redaction(&redact, &target, now)?;
                        done.held += 1;
                        continue;
                    }

                    let blobs_dir = self.paths.blobs.clone();
                    crate::purge::execute(
                        &mut self.log,
                        &mut self.state,
                        &ops,
                        &blobs_dir,
                        &redact,
                        &target,
                        now,
                    )?;
                    done.destroyed += 1;
                }
                crate::due::Work::ExpireSnapshot { .. } => done.expired += 1,
            }
        }

        // Copies whose retention has elapsed. Held any longer they stop being a
        // safety net and become a second archive of exactly the material
        // somebody asked to have destroyed.
        done.expired += ops.expire_snapshots(now)?;

        ops.due_processed(now)?;
        Ok(done)
    }

    /// Append one event of any kind, committing it and updating the projection.
    ///
    /// The body is built by a closure because every body opens with a fresh
    /// nonce, and the nonce has to come from here — it is what makes the body's
    /// hash a hiding commitment, so a redacted event cannot be confirmed by
    /// guessing what it said.
    pub fn append<F>(
        &mut self,
        kind: Kind,
        tgt: Option<capture_core::EventId>,
        prev: Option<capture_core::EventId>,
        body: F,
    ) -> Result<capture_core::EventId>
    where
        F: FnOnce([u8; 16]) -> Vec<u8>,
    {
        let nonce = entropy::nonce()?;
        let e = self.author(kind, tgt, prev, body(nonce.0))?;
        let id = e.header.id();
        self.commit(&[e])?;
        Ok(id)
    }

    /// Order the destruction of a note, and record who it has to reach.
    ///
    /// The two halves are one call because they must not come apart. Appending
    /// the event without recording the pending set leaves a redaction that
    /// every surface reports as complete the moment it is written — for a
    /// device that has not received it and may never — and that is the one
    /// claim a redaction must never make falsely.
    ///
    /// This exists because there were two places authoring `redact` and only
    /// one of them recorded anything, which is exactly the second-path problem
    /// the ingest gate exists to avoid.
    pub fn redact(&mut self, tgt: capture_core::EventId) -> Result<capture_core::EventId> {
        self.redact_all(&[tgt])
    }

    /// Destroy several notes under one redaction.
    ///
    /// One event, not several, so a single cancellation covers all of them —
    /// splitting it would make undoing a mistake a matter of catching each one
    /// inside its own window.
    ///
    /// The header names the first target because a header holds one, and §1.1
    /// lets a redaction name sixty-four. Everything downstream reads the body:
    /// the fold queues every target, and `incremental::affected` extends by
    /// them so the cheap path reaches the same answer as a full fold.
    ///
    /// Over the cap is refused here as well as held by the fold. The fold's
    /// refusal protects a replica from a peer; this one tells the person
    /// standing here why nothing happened, which the fold cannot.
    pub fn redact_all(&mut self, tgts: &[capture_core::EventId]) -> Result<capture_core::EventId> {
        self.device_only("redact")?;
        let Some(first) = tgts.first().copied() else {
            return Err(Error::Usage("a redaction names at least one note".into()));
        };
        if tgts.len() > capture_core::body::REDACT_TARGET_CAP {
            return Err(Error::Usage(format!(
                "a redaction may name at most {} notes, and this names {}",
                capture_core::body::REDACT_TARGET_CAP,
                tgts.len()
            )));
        }

        let targets = tgts.to_vec();
        let id = self.append(Kind::REDACT, Some(first), None, |nonce| {
            let body = capture_core::body::RedactBody {
                nonce,
                scope: capture_core::body::RedactScope::WholeNote,
                targets: targets.clone(),
            };
            let mut b = Vec::new();
            minicbor::encode(&body, &mut b).expect("encoding into Vec is infallible");
            b
        })?;

        // Fixed now, and never recomputed from the roster. The realistic
        // sequence is that the phone is stolen, you retire it, and *then* you
        // redact — and a set read from the roster at report time would drop
        // the phone and announce success for the one device that never
        // received anything (§5.4).
        //
        // Membership from the log, not the projection: the projection's copy
        // is only written when a gate opens, and a local capture never opens
        // one, so a device that had not yet ingested from a peer would record
        // the redaction as owed to nobody.
        let me = self.identity.public().to_bytes();
        let members: Vec<[u8; 32]> = capture_core::roster::build(&self.log.all()?)
            .devices()
            .copied()
            .filter(|k| k != &me)
            .collect();

        if !members.is_empty() {
            Ops::open(&self.paths.ops)?.redact_awaits(&id, &members, self.now())?;
        }
        Ok(id)
    }

    /// Retire a key: stop accepting anything it authors beyond where it is now.
    ///
    /// Retires the **key**, not an origin. Retiring an origin would let a
    /// stolen device mint a fresh incarnation and walk straight back in, which
    /// would make the whole remedy evaporate on one restart (§5.3).
    ///
    /// Names a head per origin rather than a moment. The retired device
    /// chooses its own `hlc` and can backdate, and there is no causal ordering
    /// between a retirement and the events of the device being retired — so a
    /// timestamp rule is unenforceable. The per-origin chain makes "beyond
    /// this event" provable whatever the clock claims.
    pub fn retire(
        &mut self,
        key: &[u8; 32],
        supersedes: Option<capture_core::EventId>,
    ) -> Result<capture_core::EventId> {
        self.device_only("retire a device")?;
        let roster = capture_core::roster::build(&self.log.all()?);

        // Where each of that key's origins stops, as this device sees it. Read
        // from the log rather than asked for: the point of a head is that it is
        // what *was* legitimately authored, and a number supplied by hand would
        // be a guess about somebody else's history.
        let heads = self.log.heads()?;
        let mut named = Vec::new();
        for (dev, owner) in &roster.origins {
            if owner != key {
                continue;
            }
            let hex = crate::projection::dev_hex(dev);
            let Some(&seq) = heads.get(&hex) else {
                continue;
            };
            let Some(last) = self
                .log
                .range(&hex, seq, seq)?
                .first()
                .map(|e| e.header.id())
            else {
                continue;
            };
            named.push(capture_core::body::RetiredHead {
                dev: *dev,
                seq,
                last,
            });
        }

        let key = *key;
        let id = self.append(Kind::DEVICE_RETIRE, None, None, move |nonce| {
            let body = capture_core::body::RetireBody {
                nonce,
                pubkey: key,
                heads: named,
                supersedes,
            };
            let mut b = Vec::new();
            minicbor::encode(&body, &mut b).expect("encoding into Vec is infallible");
            b
        })?;

        // And stop knowing how to phone it.
        //
        // The retirement is the fact; the address, the handshake key and the
        // pairing grant are local notes about how to reach the device, and
        // nothing removed them. That left a retired phone dialable from the
        // remembered-address path — the inbound door refused it and this device
        // rang it up anyway.
        //
        // After the append, and not fatal if it fails: the event is what
        // matters, and a leftover row is now inert rather than dangerous.
        if let Err(e) = crate::ops::Ops::open(&self.paths.ops).and_then(|o| o.forget_peer(&key)) {
            tracing::warn!(%e, "retired the device but could not forget how to reach it");
        }
        Ok(id)
    }

    /// Re-admit a key, co-signed by a second one.
    ///
    /// The only event whose validity does not descend from current roster
    /// membership, and it exists because any member may retire any member: one
    /// compromised or malfunctioning device can retire every other, after which
    /// no `device_add` can help because there are no members left to sign one.
    ///
    /// The co-signature covers the subject rather than the event id, because
    /// the id covers the body hash and the body is where the co-signature
    /// lives. Forging one needs two compromised devices *and* being in the room
    /// with them.
    pub fn readmit_with(
        &mut self,
        subject: &Admitted,
        cosigner: &[u8; 32],
        cosign: &[u8; 64],
        nonce: [u8; 16],
    ) -> Result<capture_core::EventId> {
        self.device_only("re-admit a device")?;
        if cosigner == &subject.pubkey {
            return Err(crate::Error::Usage(
                "a re-admission needs two different keys — the subject cannot vouch for itself"
                    .into(),
            ));
        }

        // The nonce is supplied rather than minted here. Every other body gets
        // a fresh one from this layer, and this is the exception: the
        // co-signature covers the nonce, and the two devices signing have no
        // channel to agree one over beyond the person carrying it between them.
        let (pubkey, incarnation) = (subject.pubkey, subject.incarnation);
        let (cosigner, cosign) = (*cosigner, *cosign);
        self.append(Kind::DEVICE_READMIT, None, None, move |_| {
            let body = capture_core::body::ReadmitBody {
                nonce,
                pubkey,
                incarnation,
                cosigner,
                cosign,
            };
            let mut b = Vec::new();
            minicbor::encode(&body, &mut b).expect("encoding into Vec is infallible");
            b
        })
    }

    /// Admit another device: this one vouching for its key.
    ///
    /// The event a pairing produces. Every other device learns the newcomer by
    /// folding this rather than by pairing with it, which is what makes
    /// pairing one physical gesture instead of one per pair of devices (§5.3).
    ///
    /// The subject's origin is not named — it is derived from the key and
    /// incarnation — so an admission cannot claim an origin the subject does
    /// not own, including one another device is already using.
    pub fn admit(&mut self, subject: &Admitted) -> Result<capture_core::EventId> {
        self.device_only("admit a device")?;
        let (pubkey, incarnation, noise) = (subject.pubkey, subject.incarnation, subject.noise);
        self.append(Kind::DEVICE_ADD, None, None, move |nonce| {
            let body = capture_core::body::OriginClaimBody {
                nonce,
                pubkey,
                incarnation,
                // Without it the newcomer is a member nobody can dial.
                noise: Some(noise),
                role: None,
                name: None,
            };
            let mut b = Vec::new();
            minicbor::encode(&body, &mut b).expect("encoding into Vec is infallible");
            b
        })
    }

    /// Author several events of one kind and make them durable together.
    ///
    /// One commit rather than one per event, which matters because a commit is
    /// not cheap: it appends to the log, re-folds what the arrivals touched,
    /// advances the identity and marks the device active — several durable
    /// writes across three databases, about seventy milliseconds of them.
    ///
    /// The review session is what asked for this. Offering five notes writes
    /// five `shown` events, and doing that one at a time cost a third of a
    /// second before the pane could draw — a delay on opening a tab, which is
    /// exactly where somebody notices one.
    pub fn append_all<F>(
        &mut self,
        kind: Kind,
        targets: &[capture_core::EventId],
        body: F,
    ) -> Result<Vec<capture_core::EventId>>
    where
        F: Fn([u8; 16], capture_core::EventId) -> Vec<u8>,
    {
        let mut events = Vec::with_capacity(targets.len());
        for tgt in targets {
            let nonce = entropy::nonce()?;
            let e = self.author(kind, Some(*tgt), None, body(nonce.0, *tgt))?;

            // Appended as it is authored. The next event's sequence and chain
            // are read back from the log, so they are only right once this one
            // is in it.
            self.log.append(&e)?;
            events.push(e);
        }
        if events.is_empty() {
            return Ok(Vec::new());
        }

        // The expensive half, once for the batch.
        self.settle(&events)?;
        Ok(events.iter().map(|e| e.header.id()).collect())
    }

    /// Advance this device's clock to at least a stamp it has seen.
    ///
    /// # The guarantee this restores
    ///
    /// `hlc.rs` says causality is preserved "by one thing and one thing only: on
    /// receipt, the local clock advances to at least the incoming value", and
    /// walks through what goes wrong otherwise — an edit authored after reading a
    /// peer's event carries a lower stamp than the event it supersedes, so the
    /// fold sorts the correction *before* the thing it corrects and every
    /// last-writer-wins rule in §6 resolves the wrong way.
    ///
    /// That is what was happening. `HlcState::observe` existed, was documented as
    /// mandatory, was tested directly, and had no caller anywhere outside the
    /// test harness. So ingest never adopted: two devices' conflicts were settled
    /// by whichever machine's wall clock happened to be further ahead, which is
    /// the behaviour of the clamping draft the module rejects — reached not by
    /// deciding to clamp but by never adopting at all.
    ///
    /// Persisted immediately, for the reason `restore` exists: a clock advance
    /// that lives only in memory is undone by the next restart, and the next
    /// event issued reuses stamps this device has already been told about.
    ///
    /// Cheap enough to call per round rather than per event — the caller passes
    /// the highest stamp it saw, and `observe` is monotonic, so one call with the
    /// maximum is identical to a call per event.
    pub fn adopt(&mut self, incoming: &capture_core::Hlc) -> Result<()> {
        let before = self.clock.persist();
        self.clock.observe(incoming, self.now());
        let (wall, counter) = self.clock.persist();
        if (wall, counter) == before {
            // Already at or ahead of it. Not writing is the point: this runs on
            // every round, and the common case is a peer whose clock agrees.
            return Ok(());
        }
        let seq = self.identity.watermark().highest_seq;
        self.identity.advance(&self.paths, seq, wall, counter)?;
        Ok(())
    }

    /// Author an event under this device's origin.
    fn author(
        &mut self,
        kind: Kind,
        tgt: Option<capture_core::EventId>,
        prev: Option<capture_core::EventId>,
        body: Vec<u8>,
    ) -> Result<Envelope> {
        if let Some(agent) = &self.agent {
            refuse_agent_credential(&agent.name, kind, &body)?;
        }
        let dev = self.signer_dev();
        let seq = self.next_seq()?;
        let hlc = self.clock.issue(self.now(), dev);

        let header = Header {
            v: ENVELOPE_VERSION,
            dev,
            seq,
            hlc,
            kind,
            tgt,
            prev,
            occ: None,
            chain: self.chain_tip()?,
            bhash: BodyHash::of(&body),
        };
        let sig = match &self.agent {
            Some(a) => a.signing().sign(&header.id().0).to_bytes(),
            None => self.identity.signing().sign(&header.id().0).to_bytes(),
        };
        Ok(Envelope {
            header,
            body: Some(body),
            sig,
        })
    }

    /// The origin this session's own writes are signed under.
    fn signer_dev(&self) -> capture_core::Dev {
        self.agent
            .as_ref()
            .map_or_else(|| self.identity.dev(), |a| a.dev())
    }

    /// Refuse an act that is the person's or the device's to take.
    ///
    /// The roster already refuses membership changes signed by an agent; this
    /// stops them, and redaction, before anything is written at all.
    fn device_only(&self, what: &str) -> Result<()> {
        match &self.agent {
            Some(a) => Err(Error::Refused(format!(
                "{} is an agent, and an agent cannot {what}; nothing was written",
                a.name
            ))),
            None => Ok(()),
        }
    }

    /// The agent this session writes as, if it is not the device.
    pub fn acting(&self) -> Option<&str> {
        self.agent.as_ref().map(|a| a.name.as_str())
    }

    /// Enrol an agent: this device admits its key with the role `agent`.
    pub fn admit_agent(&mut self, key: &crate::agents::AgentKey) -> Result<capture_core::EventId> {
        if self.agent.is_some() {
            return Err(Error::Refused("an agent cannot enrol another agent".into()));
        }
        let (pubkey, incarnation, name) = (key.public(), key.incarnation().0, key.name.clone());
        self.append(Kind::DEVICE_ADD, None, None, move |nonce| {
            let body = capture_core::body::OriginClaimBody {
                nonce,
                pubkey,
                incarnation,
                // An agent is never dialled: it has no sync endpoint.
                noise: None,
                role: Some(capture_core::body::ROLE_AGENT),
                name: Some(name),
            };
            let mut b = Vec::new();
            minicbor::encode(&body, &mut b).expect("encoding into Vec is infallible");
            b
        })
    }

    /// Append events, update the projection, then record progress.
    ///
    /// The order is the durability guarantee. The log commits first because it
    /// is the only thing that cannot be reconstructed; the projection is
    /// rebuilt from it for free, and the watermark is allowed to lag.
    fn commit(&mut self, events: &[Envelope]) -> Result<()> {
        for e in events {
            self.log.append(e)?;
        }
        self.settle(events)
    }

    /// Everything a commit does after the events are in the log.
    ///
    /// Split out because it is the expensive half and it does not have to be
    /// paid per event: the re-fold, the identity advance and the activity mark
    /// are each once-per-batch work. What cannot be shared is appending, since
    /// an event's sequence and chain are read back from the log — authoring
    /// several before appending any gives them all the same number, and the
    /// integrity check says so.
    fn settle(&mut self, events: &[Envelope]) -> Result<()> {
        let moment = self.now();
        incremental::apply(&mut self.state, &self.log, events, moment as i64)?;
        crate::projection::note_folded(&self.state, events)?;
        if events
            .iter()
            .any(|e| matches!(e.header.kind, Kind::DEVICE_ADD | Kind::ORIGIN_CLAIM))
        {
            // A local enrolment opens no gate, and the gate is what writes the
            // roster tables; without this an agent's first notes would sit in
            // the timeline until the next sync.
            self.state
                .write_agents(&capture_core::roster::build(&self.log.all()?))?;
        }

        if !events.is_empty() {
            // Each origin's watermark from its own events only. An agent's
            // sequence numbers are its own; handing one to the device's
            // watermark would make the next open think the log had lost the
            // device's events and mint it a new origin.
            let (wall, counter) = self.clock.persist();
            let me = self.identity.dev();
            let mine = events
                .iter()
                .filter(|e| e.header.dev == me)
                .map(|e| e.header.seq)
                .max();
            let seq = mine.unwrap_or(self.identity.watermark().highest_seq);
            self.identity.advance(&self.paths, seq, wall, counter)?;
            if let Some(a) = &self.agent {
                let dev = a.dev();
                if let Some(seq) = events
                    .iter()
                    .filter(|e| e.header.dev == dev)
                    .map(|e| e.header.seq)
                    .max()
                {
                    crate::agents::advance(&self.paths, &a.name, seq)?;
                }
            }
        }

        // Nothing records "the device was used" here any more.
        //
        // It used to: a timestamp written to `ops.db` on every commit, which
        // cost a disk sync — thirteen milliseconds of every write — for a copy
        // of something the log had already stored one column away. Every event
        // carries the device that wrote it and the moment it was written, so
        // `Log::last_wall` derives the same answer when the question is asked,
        // which is rarely, instead of paying for it on every write.
        Ok(())
    }

    fn next_seq(&self) -> Result<u64> {
        next_seq(&self.log, &self.signer_dev())
    }

    fn chain_tip(&self) -> Result<Option<capture_core::EventId>> {
        chain_tip(&self.log, &self.signer_dev())
    }
}

/// Refuse an agent's text that holds a secret (D3), judged by `secret::find`.
///
/// A person's text is flagged and kept; an agent's is refused, because an
/// agent has no reason to store a secret and nothing it is refused costs the
/// person anything. Checked on every kind that carries free text a note is
/// made of, before anything is signed.
fn refuse_agent_credential(name: &str, kind: Kind, body: &[u8]) -> Result<()> {
    let text = match kind {
        Kind::CAPTURE => minicbor::decode::<capture_core::body::CaptureBody>(body)
            .ok()
            .map(|b| b.text),
        Kind::EDIT => minicbor::decode::<capture_core::body::EditBody>(body)
            .ok()
            .map(|b| b.text),
        _ => None,
    };
    if let Some(found) = text.as_deref().and_then(crate::secret::find) {
        return Err(Error::Refused(format!(
            "refused: this text looks like it holds a secret: {found}. \
             {name} is an agent, and nothing was written. Agents do not store secrets; \
             leave the value where it is kept and write about it in words. \
             `capture read --stdin` runs the same check without writing."
        )));
    }
    Ok(())
}

/// The next free position in an origin's sequence.
///
/// From the log's heads, never from the watermark: the watermark is written
/// after the event commits and is allowed to lag, so reading it would hand back
/// a number that is already taken.
fn next_seq(log: &Log, dev: &capture_core::Dev) -> Result<u64> {
    Ok(log.heads()?.get(&dev_hex(dev)).copied().unwrap_or(0) + 1)
}

fn chain_tip(log: &Log, dev: &capture_core::Dev) -> Result<Option<capture_core::EventId>> {
    log.chain_tip(dev)
}

/// What a capture turned into.
pub struct Captured {
    /// The note's permanent name.
    pub slug: String,
}

/// Build a capture body, without needing a store.
///
/// Deliberately free of any store handle. Everything a capture body holds — the
/// nonce, the zone, the ambient facts — comes from this machine, so a capture
/// can be fully formed and written to the spool even when the store cannot be
/// opened at all. That case is not exotic: a disk that has filled up is exactly
/// a disk whose databases will not open.
pub fn capture_body(text: &str) -> Result<Vec<u8>> {
    capture_body_in(text, None)
}

/// The same, carrying where the text came from.
///
/// For a share-style capture: something was shared out of another application
/// and the URL it came from is worth keeping, because a quotation without its
/// source is a thing you cannot go back to. §2.3's envelope has carried a
/// `source_url` field since M1 with nothing able to fill it — the desktop has
/// no share gesture, and the phone is the first surface that does.
pub fn capture_body_from(text: &str, source_url: Option<&str>) -> Result<Vec<u8>> {
    let nonce = entropy::nonce()?;
    let mut ambient = ambient::collect(&ambient::Host);
    ambient.source_url = source_url.map(String::from);

    Ok(encode(&CaptureBody {
        nonce: nonce.0,
        text: text.to_string(),
        tz: Some(local_zone()),
        ambient,
        blob: None,
    }))
}

/// A capture whose content is bytes rather than words (§5.6).
///
/// The text stays empty and that is deliberate: §2.2 says a voice note has no
/// text at capture time, and §4.3 forbids deriving a slug from a later
/// transcript — machine output changes, and a note's permanent name must not.
/// So it is named from its date, and the words arrive later as an edit if they
/// arrive at all.
///
/// The bytes are stored before this is called. A reference to a blob nobody
/// holds would be a note pointing at nothing, and the ordering is what makes
/// that impossible rather than unlikely.
pub fn capture_body_with_blob(text: &str, blob: capture_core::body::BlobRef) -> Result<Vec<u8>> {
    let nonce = entropy::nonce()?;
    Ok(encode(&CaptureBody {
        nonce: nonce.0,
        text: text.to_string(),
        tz: Some(local_zone()),
        ambient: ambient::collect(&ambient::Host),
        blob: Some(blob),
    }))
}

/// The same, carrying a zone chosen by the caller.
///
/// Used where a capture continues an existing one rather than being made now —
/// splitting a recurring series, for instance. Inheriting the original's zone
/// keeps the two halves on the same clock; taking this machine's would move the
/// continuation to wherever the split happened to be performed.
pub fn capture_body_in(text: &str, tz: Option<&str>) -> Result<Vec<u8>> {
    let nonce = entropy::nonce()?;
    Ok(encode(&CaptureBody {
        nonce: nonce.0,
        text: text.to_string(),
        // Recorded now because it cannot be recovered later, and day grouping
        // depends on it: a note captured at 23:40 in one zone must not move to
        // a different day when read in another.
        tz: Some(tz.map(String::from).unwrap_or_else(local_zone)),
        ambient: ambient::collect(&ambient::Host),
        blob: None,
    }))
}

/// Milliseconds since the epoch.
///
/// The single wall-clock read in the writing path. Everything below takes the
/// value as an argument, which is what makes the fold reproducible: it cannot
/// consult a clock even by accident, because it cannot name one.
fn now_ms() -> u64 {
    jiff::Timestamp::now().as_millisecond().max(0) as u64
}

/// The zone this machine is set to.
///
/// One definition, in `notifier`, because the notification budget is the other
/// thing that needs it and a capture misfiled by a day and a notification at
/// 02:00 should not be able to disagree about what zone this is.
fn local_zone() -> String {
    crate::notifier::local_zone()
}

pub(crate) fn encode<T: minicbor::Encode<()>>(v: &T) -> Vec<u8> {
    let mut b = Vec::new();
    minicbor::encode(v, &mut b).expect("encoding into Vec is infallible");
    b
}

pub(crate) fn dev_hex(d: &capture_core::Dev) -> String {
    d.0.iter().map(|b| format!("{b:02x}")).collect()
}

/// What became of a capture.
pub enum Committed {
    /// In the log, under this name.
    Stored(String),
    /// In the spool, because the store would not take it. Safe, not yet
    /// findable, and committed on the next successful write.
    Spooled,
}

/// Store a capture, falling back to the spool if anything at all goes wrong.
///
/// # Why the body is built before the store is opened
///
/// Opening is one of the things that can fail — a full disk is exactly a disk
/// whose databases will not open — and a capture that only exists after a
/// successful open has nothing left to rescue when the open is what failed. So
/// everything the body needs comes from this machine: the nonce, the zone, the
/// ambient facts.
///
/// # Why a spooled capture is not an error
///
/// The interface accepted it and it is durable. Reporting failure would send
/// someone off to retype something that is already safe, which is a worse
/// outcome than the delay in it becoming searchable.
pub fn capture(paths: &StorePaths, text: &str) -> Result<Committed> {
    commit_body(paths, &capture_body(text)?)
}

/// Store a body that has already been built.
///
/// The spool fallback lives here rather than in each caller, because there is
/// now more than one way to build a capture body — a typed one and a shared
/// one — and two copies of "and if that fails, spool it" is one copy that
/// eventually does not.
pub fn commit_body(paths: &StorePaths, body: &[u8]) -> Result<Committed> {
    match Session::open_for_capture(paths.clone()).and_then(|mut s| s.capture(body)) {
        Ok(c) => Ok(Committed::Stored(c.slug)),
        // Never spooled. The spool holds bodies, not signatures, and is
        // drained under the device's key: an agent's capture parked there
        // would come back out as the person's.
        Err(e) if paths.acting.is_some() => Err(e),
        Err(store_failed) => {
            spool::push(&paths.spool, body).map_err(|spool_failed| {
                // Both places gone. The only case where a capture is genuinely
                // lost, so it says so rather than reporting the second failure
                // and quietly hiding the first.
                Error::Usage(format!(
                    "could not store this capture and could not spool it either.\n\
                     \n  store:  {store_failed}\n  spool:  {spool_failed}"
                ))
            })?;
            tracing::warn!(%store_failed, "capture spooled");
            Ok(Committed::Spooled)
        }
    }
}
