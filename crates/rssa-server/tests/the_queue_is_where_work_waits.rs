//! The download lane admits a job only when it has room to run it.
//!
//! # The class: a backlog somewhere with no meter on it
//!
//! The lane used to take every job off the channel the moment it arrived and
//! spawn a task, which *then* waited on the per-host and global semaphores. The
//! work still waited — it just waited somewhere nothing was counting.
//!
//! Four separate confusions followed from that one line, and each looked like
//! its own bug:
//!
//! - **`queue_depth` read zero while every run took a minute.** It measures the
//!   channel, and the channel was always empty. An operator watching the TUI
//!   saw an idle engine.
//! - **`[engine].fetch_jobs` bounded nothing.** Its own documentation says
//!   "raise it if the TUI shows jobs being dropped", and `JobDropped
//!   { QueueFull }` could essentially never fire.
//! - **Nothing bounded the spawned set.** 1,661 feeds firing spawned 1,661
//!   tasks, each holding its job, with no configured limit in the way.
//! - **Run durations were mostly queueing.** `RunStarted` is published inside
//!   the task, so a publisher answering in 200ms was recorded as a 60-second
//!   run — which makes the run history useless for finding a slow one.
//!
//! Measured, on 300 feeds firing every minute against a deliberately
//! under-provisioned lane (2 concurrent, a 64-deep queue):
//!
//! ```text
//! before   peak queue 0/64    0 dropped     median run 61.5s
//! after    peak queue 64/64   286 dropped   backpressure visible
//! ```
//!
//! Dropping is the *right* answer for a lane that cannot keep up. The defect
//! was that it never happened, and the work piled into memory instead.
//!
//! # Why this is a source check
//!
//! The property is one `if` on a `select!` arm, and its absence is invisible in
//! any behaviour a small test can produce — it only shows under a load that
//! saturates the lane. A test that spun up a pool, a registry and twenty slow
//! downloaders to observe it would take longer to write, longer to run, and
//! would still be checking that one guard is there.

use std::path::Path;

fn lane() -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine/download.rs"))
        .expect("download.rs is readable")
}

#[test]
fn a_job_is_taken_from_the_channel_only_when_there_is_room_to_run_it() {
    let source = lane();

    // The arm that pulls from the channel must be conditional on the spawned
    // set having room.
    let arm = source
        .split("jobs.recv()")
        .nth(1)
        .expect("the lane reads from the job channel");
    let guard = arm
        .lines()
        .next()
        .expect("the recv arm is on one line with its guard");

    assert!(
        guard.contains("tasks.len()"),
        "`jobs.recv()` has no guard on the spawned set, so the lane empties the \
         channel as fast as the scheduler fills it and the backlog moves into \
         an unmetered pile of tasks. `queue_depth` then reads zero while runs \
         take a minute, `fetch_jobs` bounds nothing, and `JobDropped` never \
         fires. Got: `{guard}`"
    );
    assert!(
        guard.contains("max_concurrent"),
        "the guard must bound the spawned set by the configured concurrency, \
         not by a literal — otherwise raising `max_concurrent` does not raise \
         what the lane will actually run. Got: `{guard}`"
    );
}

#[test]
fn finished_tasks_are_reaped_before_new_ones_are_admitted() {
    // The guard above only works if the set shrinks. `biased` puts the reap arm
    // first, so a full set drains before the lane looks at the channel again —
    // without it the lane would admit nothing until a task happened to finish
    // between polls.
    let source = lane();
    let select = source
        .split("tokio::select! {")
        .nth(1)
        .expect("the lane selects");

    let biased = select.find("biased").expect("the select is biased");
    let reap = select
        .find("tasks.join_next()")
        .expect("the lane reaps finished tasks");
    let recv = select.find("jobs.recv()").expect("the lane reads jobs");

    assert!(
        biased < reap && reap < recv,
        "the reap arm must come before the recv arm under `biased`, or a full \
         spawned set is drained only by luck"
    );
}

#[test]
fn the_queue_capacity_is_configurable_and_reported() {
    // `fetch_jobs` is what bounds the backlog now that the backlog is in the
    // channel, and `/metrics` is where an operator sees it fill. Both were
    // present before and neither meant anything; this is what says they do.
    let engine =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine/mod.rs"))
            .expect("mod.rs is readable");

    assert!(
        engine.contains("queue_depth: (self.jobs_capacity - self.jobs.capacity())"),
        "queue depth must be the channel's used slots"
    );
    assert!(
        engine.contains("config.engine.fetch_jobs"),
        "the queue's capacity must come from `[engine].fetch_jobs`"
    );
}
