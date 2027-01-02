//! One independent task per adopted Windows slot. A pending receipt always
//! takes precedence over polling. Recovery never has the image to print again.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use tokio::fs;

use super::poller::{
    clip, interval_from_header, report_result, DeviceReport, JobHandout, JobResult, POLL_PATH,
    UNREACHABLE_INTERVAL,
};
use super::windows::{dimensions, status};
use super::windows_queue::{self, Queue};
use crate::config::{self, Settings};

const TRIES: u8 = 10;
const WINDOW: u64 = 600;

#[derive(Serialize)]
struct Report<'a> {
    #[serde(flatten)]
    device: DeviceReport,
    printable_width_mm: u32,
    printable_height_mm: u32,
    sheet: &'a str,
}

fn report<'a>(id: &str, queue: &Queue, sheet: &'a str, reachable: bool) -> Report<'a> {
    let (width, height) = dimensions(queue);
    Report {
        device: DeviceReport {
            installation_id: id.to_owned(),
            driver: "windows-queue",
            model: Some(queue.name.chars().take(64).collect()),
            protocol_version: Some(2),
            dpi: windows_queue::raster_dpi(queue.dpi).map(|dpi| dpi as u16),
            transport: "windows",
            address: String::new(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            paper_state: None,
            power_level: None,
            printer_reachable: reachable,
            cassette: None,
        },
        printable_width_mm: width,
        printable_height_mm: height,
        sheet,
    }
}

fn problem(queue: &Queue, installed: Option<&Queue>) -> Option<&'static str> {
    match installed.filter(|q| q.name == queue.name) {
        None => Some("missing"),
        Some(q) if q != queue || windows_queue::raster_dpi(q.dpi).is_none() => Some("changed"),
        _ => None,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// Never forward an old server's receipt to a new one, even if both use job 1.
// No address, slot, API key, printer name or recipient in the file or its name.
fn journal(directory: &Path, settings: &Settings) -> PathBuf {
    let mut hash = Sha256::new();
    hash.update(settings.endpoint(POLL_PATH));
    hash.update([0]);
    hash.update(&settings.installation_id);
    directory.join(format!("{:x}.json", hash.finalize()))
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    job: i64,
    // None is a crash between accepting the job and recording EndDoc's answer.
    ok: Option<bool>,
    attempts: u8,
    next: u64,
    expires: u64,
}

impl Receipt {
    fn new(job: i64) -> Self {
        Self {
            job,
            ok: None,
            attempts: 0,
            next: 0,
            expires: now() + WINDOW,
        }
    }

    async fn save(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        let data = serde_json::to_vec(self)?;
        tokio::task::spawn_blocking(move || {
            let tmp = path.with_extension("tmp");
            let mut file = std::fs::File::create(&tmp)?;
            std::io::Write::write_all(&mut file, &data)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(tmp, path)
        })
        .await?
    }

    async fn load(path: &Path) -> io::Result<Option<Self>> {
        match fs::read(path).await {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        }
    }
}

type Pace = (&'static str, Duration);

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after")
        .map(|header| interval_from_header(header.to_str().ok()))
}

fn refused(code: StatusCode) -> bool {
    matches!(code, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

fn permanent(code: StatusCode) -> bool {
    code.is_client_error()
        && !refused(code)
        && !matches!(
            code,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

async fn unknown(path: &Path, job: i64) -> io::Result<Pace> {
    fs::rename(path, path.with_extension(format!("{job}.unknown"))).await?;
    Ok(("unknown", UNREACHABLE_INTERVAL))
}

// Only our expired <server-slot digest>.<job>.unknown markers, never pending results.
async fn prune(directory: &Path, at: SystemTime) -> io::Result<()> {
    let mut files = fs::read_dir(directory).await?;
    while let Some(file) = files.next_entry().await? {
        let name = file.file_name();
        let Some((digest, job)) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".unknown"))
            .and_then(|s| s.split_once('.'))
        else {
            continue;
        };
        if digest.len() != 64
            || !digest.bytes().all(|c| c.is_ascii_hexdigit())
            || job.parse::<u64>().is_err()
        {
            continue;
        }
        let Ok(meta) = file.metadata().await else {
            continue;
        };
        if meta.is_file()
            && meta
                .modified()
                .ok()
                .and_then(|t| at.duration_since(t).ok())
                .is_some_and(|age| age.as_secs() > 28 * 86400)
        {
            let _ = fs::remove_file(file.path()).await;
        }
    }
    Ok(())
}

pub fn prune_on_start(app: &AppHandle) {
    if let Ok(dir) = app.path().app_config_dir() {
        tauri::async_runtime::spawn(async move {
            let _ = prune(&dir.join("parcel-results"), SystemTime::now()).await;
        });
    }
}

async fn deliver(
    client: &Client,
    settings: &Settings,
    path: &Path,
    mut receipt: Receipt,
    cadence: Duration,
) -> io::Result<Pace> {
    let at = now();
    if receipt.attempts >= TRIES || at >= receipt.expires {
        // Preserve the evidence without blocking unrelated jobs in this slot.
        return unknown(path, receipt.job).await;
    }
    if receipt.next > at {
        return Ok((
            "retrying",
            Duration::from_secs((receipt.next - at).min(WINDOW)),
        ));
    }

    let pause = Duration::from_secs((5_u64 << receipt.attempts).min(90));
    receipt.attempts += 1;
    receipt.next = at + pause.as_secs();
    receipt.save(path).await?;
    let ok = receipt.ok == Some(true);
    let result = JobResult {
        ok,
        error: (!ok).then(|| clip("Check the Windows print queue before reprinting.")),
    };
    let answer = report_result(client, settings, receipt.job, result).await;
    let mut state = "retrying";
    if let Ok(response) = answer {
        if response.status().is_success() {
            fs::remove_file(path).await?;
            return Ok(if ok {
                ("ready", cadence)
            } else {
                ("unknown", cadence.max(UNREACHABLE_INTERVAL))
            });
        }
        if permanent(response.status()) {
            return unknown(path, receipt.job).await;
        }
        if refused(response.status()) {
            state = "refused";
        }
        if let Some(wait) = retry_after(response.headers()) {
            receipt.next = now() + wait.max(pause).as_secs();
            receipt.save(path).await?;
        }
    }
    let delay = receipt.next.min(receipt.expires).saturating_sub(now());
    Ok((state, Duration::from_secs(delay)))
}

fn decode(job: &JobHandout) -> Result<image::RgbaImage, ()> {
    if !(1..=50).contains(&job.copies) || job.image_png.len() > 12 * 1024 * 1024 {
        return Err(());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&job.image_png)
        .map_err(|_| ())?;
    // The server reports nominal 100 mm; PDF pages round out to whole dots.
    // Check the PNG itself and never resize it to the handout's nominal size.
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    // Allow a full A3 page at 300 dpi, but bound the decoded allocation.
    limits.max_image_width = Some(5100);
    limits.max_image_height = Some(5100);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode().map_err(|_| ())?.into_rgba8())
}

fn draw(queue: &Queue, job: JobHandout) -> Result<(), ()> {
    let image = decode(&job)?;
    windows_queue::print(queue, &image, job.copies.into()).map_err(|_| ())
}

async fn poll(
    client: &Client,
    settings: &Settings,
    queue: &Queue,
    sheet: &str,
    path: &Path,
    cancel: &AtomicBool,
) -> io::Result<Pace> {
    if let Some(receipt) = Receipt::load(path).await? {
        return deliver(client, settings, path, receipt, Duration::ZERO).await;
    }
    let name = queue.name.clone();
    let installed = tokio::task::spawn_blocking(move || windows_queue::inspect(&name))
        .await
        .ok()
        .and_then(Result::ok);
    let fault = problem(queue, installed.as_ref());
    let id = &settings.installation_id;
    if cancel.load(Ordering::Relaxed) {
        return Ok(("waiting", Duration::ZERO));
    }
    let Ok(response) = client
        .post(settings.endpoint(POLL_PATH))
        .header("X-API-Key", &settings.api_key)
        .json(&report(id, queue, sheet, fault.is_none()))
        .send()
        .await
    else {
        return Ok(("unreachable", UNREACHABLE_INTERVAL));
    };
    let wait = retry_after(response.headers()).unwrap_or_else(|| interval_from_header(None));
    let slow = wait.max(UNREACHABLE_INTERVAL);
    match response.status() {
        StatusCode::NO_CONTENT => return Ok((fault.unwrap_or("waiting"), wait)),
        StatusCode::CONFLICT => {
            let disabled = response
                .json::<serde_json::Value>()
                .await
                .is_ok_and(|body| body["detail"] == "device_labels_disabled");
            return Ok((if disabled { "disabled" } else { "changed" }, wait));
        }
        code if refused(code) => return Ok(("refused", slow)),
        code if code.is_server_error() => return Ok(("unreachable", slow)),
        StatusCode::OK => (),
        _ => return Ok(("invalid", slow)),
    }
    let Ok(job) = response.json::<JobHandout>().await else {
        return Ok(("invalid", slow));
    };
    if job.job_id <= 0
        || fs::try_exists(path.with_extension(format!("{}.unknown", job.job_id))).await?
    {
        return Ok(("unknown", slow));
    }
    let mut receipt = Receipt::new(job.job_id);
    receipt.save(path).await?;
    let printed = if fault.is_none() && !cancel.load(Ordering::Relaxed) {
        status(id, "printing");
        let device = queue.clone();
        matches!(
            tokio::task::spawn_blocking(move || draw(&device, job)).await,
            Ok(Ok(()))
        )
    } else {
        false
    };
    receipt.ok = Some(printed);
    receipt.save(path).await?;
    deliver(client, settings, path, receipt, wait).await
}

pub async fn run(
    app: AppHandle,
    queue: Queue,
    sheet: String,
    installation_id: String,
    cancel: Arc<AtomicBool>,
) {
    // Keep the API key on this one server, including on 307/308 responses.
    let Ok(client) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .build()
    else {
        status(&installation_id, "unreachable");
        return;
    };
    let Ok(directory) = app
        .path()
        .app_config_dir()
        .map(|p| p.join("parcel-results"))
    else {
        status(&installation_id, "storage");
        return;
    };
    while !cancel.load(Ordering::Relaxed) {
        let (state, wait) = match config::load(&app) {
            Ok(mut settings) if settings.is_complete() => {
                settings.installation_id.clone_from(&installation_id);
                let path = journal(&directory, &settings);
                let pass = async {
                    fs::create_dir_all(&directory).await?;
                    poll(&client, &settings, &queue, &sheet, &path, &cancel).await
                };
                pass.await.unwrap_or(("storage", UNREACHABLE_INTERVAL))
            }
            _ => ("unconfigured", UNREACHABLE_INTERVAL),
        };
        status(&installation_id, state);
        if wait.is_zero() {
            tokio::task::yield_now().await;
        } else {
            let until = tokio::time::Instant::now() + wait;
            while !cancel.load(Ordering::Relaxed) {
                let left = until.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    break;
                }
                tokio::time::sleep(left.min(Duration::from_secs(1))).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn installed() -> Queue {
        Queue {
            name: String::from("desk"),
            width_px: 807,
            height_px: 807,
            dpi: 203,
            paper_width_px: 807,
            paper_height_px: 807,
        }
    }

    #[test]
    fn a_missing_or_changed_device_never_speaks_for_its_neighbour() {
        let desk = installed();
        let missing = Queue {
            name: String::from("missing"),
            ..desk.clone()
        };
        let changed = Queue {
            width_px: 826,
            ..desk.clone()
        };
        assert_eq!(problem(&missing, Some(&desk)), Some("missing"));
        assert_eq!(problem(&changed, Some(&desk)), Some("changed"));
        assert_eq!(problem(&desk, Some(&desk)), None);
        assert_eq!(problem(&desk, None), Some("missing"));
        let wire = serde_json::to_value(report("test", &desk, "101", true)).unwrap();
        assert_eq!(wire["dpi"], 203);
        assert_eq!(wire["protocol_version"], 2);
        assert_eq!(wire["printer_reachable"], true);
        assert!(wire.get("enabled").is_none());
        assert!(!report("test", &desk, "101", false).device.printer_reachable);
    }

    #[test]
    fn server_handouts_preserve_the_exact_raster_not_the_nominal_paper_size() {
        for (nominal, actual) in [(800, 808), (1181, 1182)] {
            let mut png = std::io::Cursor::new(Vec::new());
            image::GrayImage::new(actual, actual)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            let job: JobHandout = serde_json::from_value(serde_json::json!({
                "job_id": 17, "copies": 2, "density": 3,
                "width_mm": 100, "height_mm": 100,
                "width_px": nominal, "height_px": nominal,
                "image_png": base64::engine::general_purpose::STANDARD.encode(png.into_inner())
            }))
            .unwrap();
            assert_eq!(decode(&job).unwrap().dimensions(), (actual, actual));
            assert_eq!(job.copies, 2);
        }
    }

    #[test]
    fn honour_both_a_batch_and_a_long_pause() {
        for seconds in [0, 300] {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert("retry-after", seconds.to_string().parse().unwrap());
            assert_eq!(retry_after(&headers), Some(Duration::from_secs(seconds)));
        }
    }

    #[test]
    fn a_different_server_or_slot_never_inherits_the_receipt() {
        let root = Path::new(".");
        let mut settings = Settings {
            installation_id: "slot-1".into(),
            server_url: "https://example.org".into(),
            ..Default::default()
        };
        let path = journal(root, &settings);
        settings.server_url.push('/');
        assert_eq!(path, journal(root, &settings));
        settings.installation_id.push('2');
        assert_ne!(path, journal(root, &settings));
        settings.installation_id.pop();
        settings.server_url.push_str("other");
        assert_ne!(path, journal(root, &settings));
    }

    #[test]
    fn retry_only_temporary_or_credentials_errors() {
        for n in 400..=499 {
            assert_eq!(
                permanent(StatusCode::from_u16(n).unwrap()),
                !matches!(n, 401 | 403 | 408 | 429)
            );
        }
        assert!(!permanent(StatusCode::BAD_GATEWAY));
    }

    #[tokio::test]
    async fn a_final_refusal_releases_the_queue_and_only_old_markers_expire() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = Settings {
            installation_id: "slot".into(),
            server_url: format!("http://{}", listener.local_addr().unwrap()),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut input = BufReader::new(&stream);
            let mut size = 0;
            loop {
                let mut line = String::new();
                assert_ne!(input.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(s) = line.to_lowercase().strip_prefix("content-length:") {
                    size = s.trim().parse().unwrap();
                }
            }
            input.read_exact(&mut vec![0; size]).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).await.unwrap();
        let path = journal(&dir, &settings);
        let receipt = Receipt::new(42);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        assert_eq!(
            deliver(&client, &settings, &path, receipt, Duration::ZERO)
                .await
                .unwrap()
                .0,
            "unknown"
        );
        server.join().unwrap();
        let marker = path.with_extension("42.unknown");
        assert!(!path.exists());
        Receipt::new(43).save(&path).await.unwrap();
        let other = dir.join("unrelated.unknown");
        fs::write(&other, b"").await.unwrap();
        let at = SystemTime::now();
        prune(&dir, at).await.unwrap();
        assert!(marker.exists());
        prune(&dir, at + Duration::from_secs(29 * 86400))
            .await
            .unwrap();
        assert!(!marker.exists() && other.exists() && path.exists());
        fs::remove_file(path).await.unwrap();
        fs::remove_file(other).await.unwrap();
        fs::remove_dir(dir).await.unwrap();
    }

    #[tokio::test]
    async fn only_results_survive_restarts_and_two_dropped_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = Settings {
            installation_id: "slot".into(),
            server_url: format!("http://{}", listener.local_addr().unwrap()),
            api_key: "test-secret".into(),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            for attempt in 1..=3 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut input = BufReader::new(&socket);
                let mut line = String::new();
                input.read_line(&mut line).unwrap();
                assert!(line.starts_with(
                    "POST /api/v1/label-devices/jobs/17/result?installation_id=slot "
                ));
                let mut length = 0;
                loop {
                    line.clear();
                    assert_ne!(input.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(raw) = line.to_lowercase().strip_prefix("content-length:") {
                        length = raw.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                input.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"ok": true, "error": null})
                );
                if attempt == 3 {
                    socket
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .unwrap();
                }
            }
        });
        let path = journal(&std::env::temp_dir(), &settings);
        let mut receipt = Receipt::new(17);
        receipt.ok = Some(true);
        receipt.save(&path).await.unwrap();
        for attempt in 1..=3 {
            let client = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let (state, _) = poll(
                &client,
                &settings,
                &installed(),
                "101",
                &path,
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
            if attempt == 3 {
                assert_eq!(state, "ready");
                assert!(!path.exists());
            } else {
                assert_eq!(state, "retrying");
                let mut saved = Receipt::load(&path).await.unwrap().unwrap();
                assert_eq!(saved.attempts, attempt);
                assert_eq!(saved.ok, Some(true));
                assert!(saved.next > 0);
                let text = fs::read_to_string(&path).await.unwrap();
                assert!(
                    !text.contains("test-secret")
                        && !text.contains("image")
                        && !text.contains("slot")
                );
                saved.next = 0; // advance just this test past its backoff
                saved.save(&path).await.unwrap();
            }
        }
        server.join().unwrap();
    }

    #[tokio::test]
    async fn a_lost_handoff_has_no_image_and_retries_have_an_end() {
        let path = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
        let mut receipt = Receipt::new(23);
        receipt.attempts = TRIES;
        receipt.save(&path).await.unwrap();
        let (state, _) = deliver(
            &Client::new(),
            &Settings::default(),
            &path,
            receipt,
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(state, "unknown");
        let archived = path.with_extension("23.unknown");
        let saved = Receipt::load(&archived).await.unwrap().unwrap();
        assert_eq!(saved.ok, None);
        fs::remove_file(archived).await.unwrap();
    }
}
