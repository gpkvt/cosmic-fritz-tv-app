use fritz_tv_core::TunerPool;
use fritz_tv_store::Store;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::sync::oneshot;

/// Atomically claim and launch recordings whose pre-roll window has begun.
/// Capture runs in independent Tokio tasks and never takes a tuner from live TV.
pub fn start_due(
    database: PathBuf,
    pools: Arc<Mutex<HashMap<SocketAddr, TunerPool>>>,
    now: i64,
) -> Result<usize, String> {
    let store = Store::open(&database).map_err(|error| error.to_string())?;
    let jobs = store
        .claim_due_recordings(now)
        .map_err(|error| error.to_string())?;
    let mut launched = 0usize;

    for job in jobs {
        if job.ends_at.saturating_add(job.post_roll_seconds) <= now {
            store
                .update_scheduled_recording(
                    &job.programme_id,
                    "missed",
                    None,
                    Some("The app was not running during the recording window."),
                )
                .map_err(|error| error.to_string())?;
            continue;
        }

        let pools = pools.clone();
        let database = database.clone();
        tokio::spawn(async move {
            let (stop, receiver) = oneshot::channel();
            let status = Arc::new(Mutex::new(format!("Scheduled recording: {}", job.title)));
            // Scheduled captures have independent state: they may overlap each
            // other or a manual recording, so they must not overwrite the
            // single active-recording path exposed by the main application UI.
            let current_path = Arc::new(Mutex::new(None::<PathBuf>));
            let growing = Arc::new(AtomicBool::new(false));
            let mut recording = Box::pin(crate::recording::record(
                job.raw_url.clone(),
                job.title.clone(),
                pools,
                receiver,
                status,
                current_path,
                growing,
            ));
            let deadline_seconds = job
                .ends_at
                .saturating_add(job.post_roll_seconds)
                .saturating_sub(chrono::Utc::now().timestamp())
                .max(0) as u64;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(deadline_seconds);
            let result = tokio::select! {
                result = &mut recording => result,
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = stop.send(());
                    recording.await
                }
            };

            if let Ok(store) = Store::open(database) {
                match result {
                    Ok(path) => {
                        let path_text = path.to_string_lossy().to_string();
                        let _ = store.update_scheduled_recording(
                            &job.programme_id,
                            "completed",
                            Some(&path_text),
                            None,
                        );
                        let _ = notify_rust::Notification::new()
                            .summary("Recording completed")
                            .body(&format!("{} was saved.", job.title))
                            .appname("COSMIC FRITZ! TV")
                            .show();
                    }
                    Err(error) => {
                        let _ = store.update_scheduled_recording(
                            &job.programme_id,
                            "failed",
                            None,
                            Some(&error),
                        );
                        let _ = notify_rust::Notification::new()
                            .summary("Recording failed")
                            .body(&format!("{}: {}", job.title, error))
                            .appname("COSMIC FRITZ! TV")
                            .show();
                    }
                }
            }
        });
        launched += 1;
    }

    Ok(launched)
}
