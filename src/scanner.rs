//! Background loop that keeps every tracked repository in sync on its own
//! interval, plus a helper to trigger an out-of-band sync on demand.

use std::time::{Duration, Instant};

use tokio::task;

use crate::db::{self, Repo};
use crate::git;
use crate::AppState;

/// How often we check whether any repository has become due.
const TICK_SECS: u64 = 5;

fn lock(state: &AppState) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    state.db.lock().expect("database lock poisoned")
}

/// Run one repository sync on a blocking thread and record the outcome.
pub fn trigger_sync(state: AppState, repo: Repo) {
    // Skip repos with a sync in flight: interleaved streams race on the clone's odb.
    if !state
        .sync_locks
        .lock()
        .expect("sync lock poisoned")
        .insert(repo.id)
    {
        return;
    }
    let creds = {
        let conn = lock(&state);
        repo.credential_id
            .and_then(|id| db::get_credential_for_user(&conn, id, repo.owner_id))
            .map(|c| (c.username, c.secret))
    };
    task::spawn_blocking(move || {
        // git work is blocking; keep it off the async runtime and off the DB lock.
        let result = git::sync_repo(
            &repo,
            &state.config.backups_dir,
            creds.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
            &state.progress,
            &state.events,
        );
        state
            .sync_locks
            .lock()
            .expect("sync lock poisoned")
            .remove(&repo.id);
        let conn = lock(&state);
        db::record_sync_result(&conn, repo.id, &result);
        state.progress.clear(repo.id);
        let _ = state.events.send(());
    });
}

/// Spawn the background scanner. Call once the tokio runtime is running.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(TICK_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Relative timestamps ("5 min ago") would otherwise freeze between syncs.
        let mut last_beat = Instant::now();
        loop {
            ticker.tick().await;

            db::cleanup_sessions(&lock(&state));

            // Claiming bumps last_sync_at, so a slow sync can't be picked up twice.
            let due = db::repos_due_for_sync(&lock(&state), db::now_secs());

            for repo in due {
                trigger_sync(state.clone(), repo);
            }

            if last_beat.elapsed() >= Duration::from_secs(60) {
                last_beat = Instant::now();
                let _ = state.events.send(());
            }
        }
    });
}
