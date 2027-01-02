//! Only queues explicitly selected on this PC may ask the server for work.
use super::{
    windows_poller,
    windows_queue::{self, Queue},
};
use crate::config::{self, Settings};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex, MutexGuard,
    },
};
use tauri::AppHandle;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Selection {
    pub queue: Queue,
    pub sheet: String,
    pub slot: String,
}

#[derive(Serialize)]
pub struct Choice {
    queue: Queue,
    sheet: Option<String>,
    reason: Option<String>,
}

#[derive(Serialize)]
pub struct State {
    enabled: bool,
    selected: Vec<Selection>,
    outcomes: HashMap<String, String>,
}

static CONFIG: Mutex<()> = Mutex::new(());
pub fn lock() -> Result<MutexGuard<'static, ()>, String> {
    CONFIG.lock().map_err(|_| "Settings unavailable".to_owned())
}

static STATUS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
pub fn status(id: &str, state: &str) {
    if let Ok(mut rows) = STATUS.lock() {
        let slot = id.rsplit(':').next().unwrap_or_default();
        if rows.get(slot).map(String::as_str) != Some(state) {
            log::info!(
                "Parcel queue {}: {}",
                slot.chars().take(8).collect::<String>(),
                state
            );
            rows.insert(slot.to_owned(), state.to_owned());
        }
    }
}

pub fn dimensions(q: &Queue) -> (u32, u32) {
    let mm = |p: u32| (u64::from(p) * 254 / (10 * u64::from(q.dpi.max(1)))) as u32;
    (mm(q.width_px), mm(q.height_px))
}

fn classify(q: &Queue) -> Result<&'static str, &'static str> {
    let lower = q.name.to_lowercase();
    if lower.trim().is_empty()
        || q.name.chars().count() > 64
        || q.name.chars().any(char::is_control)
    {
        return Err("Unsupported queue name");
    }
    if [
        "pdf",
        "onenote",
        "fax",
        "xps",
        "print to file",
        "document writer",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return Err("Virtual printers need an interactive session");
    }
    if windows_queue::raster_dpi(q.dpi).is_none() {
        return Err("Unsupported resolution or driver unavailable");
    }
    let (w, h) = dimensions(q);
    if w.min(h) < 100 || w.max(h) > 430 {
        return Err("A 100 mm square must fit the printable area");
    }
    let paper = |p: u32| (f64::from(p) * 25.4 / f64::from(q.dpi)).round() as u32;
    match (paper(q.paper_width_px), paper(q.paper_height_px)) {
        (208..=212, 295..=299) => Ok("A4"),
        (295..=299, 418..=422) => Ok("A3"),
        (..=150, ..=150) => Ok("101"),
        _ => Err("Choose label stock, portrait A4 or portrait A3"),
    }
}

async fn installed() -> Result<Vec<Queue>, String> {
    tauri::async_runtime::spawn_blocking(windows_queue::list)
        .await
        .map_err(|_| "Printer discovery failed".to_owned())?
}
#[tauri::command]
pub async fn parcel_inventory() -> Result<Vec<Choice>, String> {
    Ok(installed()
        .await?
        .into_iter()
        .map(|queue| {
            let supported = classify(&queue);
            Choice {
                queue,
                sheet: supported.ok().map(String::from),
                reason: supported.err().map(String::from),
            }
        })
        .collect())
}

#[tauri::command]
pub fn parcel_state(app: AppHandle) -> Result<State, String> {
    let _guard = lock()?;
    let s = config::load(&app).map_err(|e| e.to_string())?;
    Ok(State {
        enabled: s.parcel_enabled,
        selected: s.parcel_queues,
        outcomes: STATUS
            .lock()
            .map_err(|_| "Queue status unavailable")?
            .clone(),
    })
}

fn choose(settings: &mut Settings, queue: Queue) -> Result<(), String> {
    let sheet = classify(&queue)?.to_owned();
    if settings
        .parcel_queues
        .iter()
        .any(|x| x.queue == queue && x.sheet == sheet)
    {
        return Ok(());
    }
    settings
        .parcel_queues
        .retain(|x| x.queue.name != queue.name);
    if settings.parcel_queues.len() >= 12 {
        return Err("Choose up to 12 printers".into());
    }
    settings.parcel_queues.push(Selection {
        queue,
        sheet,
        slot: Uuid::new_v4().simple().to_string()[..24].to_owned(),
    });
    Ok(())
}

#[tauri::command]
pub async fn parcel_select(app: AppHandle, name: String, selected: bool) -> Result<(), String> {
    let queue = if selected {
        Some(
            installed()
                .await?
                .into_iter()
                .find(|q| q.name == name)
                .ok_or("Printer missing")?,
        )
    } else {
        None
    };
    let _guard = lock()?;
    let mut settings = config::load_with_identity(&app).map_err(|e| e.to_string())?;
    if let Some(q) = queue {
        choose(&mut settings, q)?;
    } else {
        settings.parcel_queues.retain(|x| x.queue.name != name);
        if settings.parcel_queues.is_empty() {
            settings.parcel_enabled = false;
        }
    }
    save(&app, settings)
}

#[tauri::command]
pub fn parcel_enable(app: AppHandle, enabled: bool) -> Result<(), String> {
    let _guard = lock()?;
    let mut s = config::load_with_identity(&app).map_err(|e| e.to_string())?;
    if enabled && s.parcel_queues.is_empty() {
        return Err("Select a Windows printer first".into());
    }
    s.parcel_enabled = enabled;
    save(&app, s)
}
fn save(app: &AppHandle, s: Settings) -> Result<(), String> {
    config::save(app, &s).map_err(|e| e.to_string())?;
    reconcile(app, s)
}

pub fn start(app: &AppHandle) -> Result<(), String> {
    windows_poller::prune_on_start(app);
    let _guard = lock()?;
    let s = config::load_with_identity(app).map_err(|e| e.to_string())?;
    reconcile(app, s)
}

struct Worker {
    cancel: Arc<AtomicBool>,
    task: tauri::async_runtime::JoinHandle<()>,
}
static WORKERS: LazyLock<Mutex<HashMap<String, Worker>>> = LazyLock::new(Mutex::default);

// A queue can finish an in-flight receipt before a replacement begins polling.
fn reconcile(app: &AppHandle, s: Settings) -> Result<(), String> {
    let base = Uuid::parse_str(&s.installation_id)
        .map_err(|_| "Invalid installation id")?
        .simple();
    let mut tasks = WORKERS.lock().map_err(|_| "Printer tasks unavailable")?;
    for (slot, worker) in tasks.iter() {
        if !s.parcel_enabled || !s.parcel_queues.iter().any(|q| &q.slot == slot) {
            worker.cancel.store(true, Ordering::Release);
        }
    }
    if !s.parcel_enabled {
        return Ok(());
    }
    for entry in s.parcel_queues {
        if entry.slot.len() != 24 || !entry.slot.bytes().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if tasks
            .get(&entry.slot)
            .is_some_and(|w| !w.cancel.load(Ordering::Acquire))
        {
            continue;
        }
        let old = tasks.remove(&entry.slot);
        let id = format!("win:{base}:{}", entry.slot);
        let app = app.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        status(&id, "starting");
        let task = tauri::async_runtime::spawn(async move {
            if let Some(worker) = old {
                let _ = worker.task.await;
            }
            if !stop.load(Ordering::Acquire) {
                windows_poller::run(app, entry.queue, entry.sheet, id, stop).await;
            }
        });
        tasks.insert(entry.slot, Worker { cancel, task });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn label() -> Queue {
        Queue {
            name: "Label".into(),
            width_px: 800,
            height_px: 800,
            paper_width_px: 800,
            paper_height_px: 800,
            dpi: 203,
        }
    }
    #[test]
    fn fit_and_sheet_use_driver_metrics() {
        assert_eq!(dimensions(&label()), (100, 100));
        assert_eq!(classify(&label()), Ok("101"));
        assert_eq!(
            classify(&Queue {
                paper_width_px: 840,
                paper_height_px: 816,
                ..label()
            }),
            Ok("101")
        );
        assert_eq!(
            classify(&Queue {
                width_px: 4760,
                height_px: 6814,
                paper_width_px: 4960,
                paper_height_px: 7014,
                dpi: 600,
                ..label()
            }),
            Ok("A4")
        );
        assert!(classify(&Queue {
            width_px: 760,
            ..label()
        })
        .is_err());
        assert!(classify(&Queue {
            name: "Print to PDF".into(),
            ..label()
        })
        .is_err());
    }
    #[test]
    fn a_media_change_needs_a_new_approval() {
        let mut s = Settings::default();
        choose(&mut s, label()).unwrap();
        let slot = s.parcel_queues[0].slot.clone();
        choose(&mut s, label()).unwrap();
        assert_eq!(slot, s.parcel_queues[0].slot);
        choose(
            &mut s,
            Queue {
                paper_width_px: 824,
                ..label()
            },
        )
        .unwrap();
        assert_ne!(slot, s.parcel_queues[0].slot);
        assert_eq!(s.parcel_queues.len(), 1);
    }
}
