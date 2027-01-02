//! Work at fixed times: scans, backups, new episodes, and tidying up at night.
use crate::db::db;
use crate::json::J;
use crate::{auth, backups, debug, error, info, libraries, p, playback, podcasts, scan, settings, share};
use anyhow::Result;
use chrono::{DateTime, Local};
use croner::Cron;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Debug, PartialEq)]
enum Job {
    Night,
    Library(String),
    /// All podcasts with this schedule
    Podcasts(String),
    Backup,
}

static CHANGED: Notify = Notify::const_new();

/// A day of the month and a day of the week have to fit both, as in the original
fn read(text: &str) -> Option<Cron> {
    Cron::new(text.trim()).with_seconds_optional().with_dom_and_dow().parse().ok()
}

pub fn is_valid(text: &str) -> bool {
    read(text).is_some()
}

/// The schedules have to be read again
pub fn restart() {
    CHANGED.notify_one();
}

fn jobs() -> Result<Vec<(Cron, Job)>> {
    let mut wanted = vec![("30 0 * * *".to_string(), Job::Night)];
    for library in libraries::all()? {
        if let Some(text) = library["settings"].opt("autoScanCronExpression") {
            wanted.push((text.to_string(), Job::Library(library.str("id"))));
        }
    }
    for text in db().texts("SELECT DISTINCT autoDownloadSchedule FROM podcasts WHERE autoDownloadEpisodes = 1 AND coalesce(autoDownloadSchedule, '') != ''", p![])? {
        wanted.push((text.clone(), Job::Podcasts(text)));
    }
    match settings::server().opt("backupSchedule") {
        Some(text) => wanted.push((text.to_string(), Job::Backup)),
        None => info!("[BackupManager] Auto Backups are disabled"),
    }
    let mut out = vec![];
    for (text, job) in wanted {
        match read(&text) {
            Some(cron) => out.push((cron, job)),
            None => error!("[CronManager] The schedule \"{text}\" of {job:?} is not valid"),
        }
    }
    Ok(out)
}

async fn run(job: Job) {
    debug!("[CronManager] {job:?} starts");
    match job {
        Job::Night => {
            playback::close_stale().await;
            if let Err(err) = auth::remove_expired() {
                error!("[CronManager] {err:#}");
            }
        }
        Job::Library(id) => scan::scan_library(&id, false).await,
        Job::Podcasts(schedule) => podcasts::check_all(&schedule).await,
        Job::Backup => drop(backups::run().await),
    }
}

pub fn start() {
    crate::work::spawn(async {
        let mut all: Vec<(Cron, Job, Option<DateTime<Local>>)> = vec![];
        let mut reload = true;
        loop {
            let now = Local::now();
            if std::mem::take(&mut reload) {
                match jobs() {
                    Ok(jobs) => all = jobs.into_iter().map(|(cron, job)| (cron.clone(), job, cron.find_next_occurrence(&now, false).ok())).collect(),
                    Err(err) => error!("[CronManager] {err:#}"),
                }
            }
            for (cron, job, next) in all.iter_mut() {
                if next.is_some_and(|n| n <= now) {
                    *next = cron.find_next_occurrence(&now, false).ok();
                    crate::work::spawn(run(job.clone()));
                }
            }
            if let Err(err) = share::close_expired() {
                error!("[ShareManager] {err:#}");
            }
            // The clock is looked at every minute, as it can change and the PC can sleep
            let until_next = all.iter().filter_map(|(_, _, next)| *next).min().map(|n| (n - Local::now()).num_milliseconds().max(0) as u64 + 20).unwrap_or(60_000);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(until_next.min(60_000))) => {}
                _ = CHANGED.notified() => reload = true,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn schedules() {
        for text in ["0 * * * *", "30 1 * * 1,3", "*/5 * * * * *", "0 0 * * 7", "15 3 1-7 * 1"] {
            assert!(is_valid(text), "{text}");
        }
        for text in ["", "61 * * * *", "a b c d e", "* *"] {
            assert!(!is_valid(text), "{text}");
        }
        // The first Monday of a month
        let from = Local.with_ymd_and_hms(2027, 1, 1, 12, 0, 0).unwrap();
        let next = read("15 3 1-7 * 1").unwrap().find_next_occurrence(&from, false).unwrap();
        assert_eq!(next, Local.with_ymd_and_hms(2027, 1, 4, 3, 15, 0).unwrap());
    }
}
