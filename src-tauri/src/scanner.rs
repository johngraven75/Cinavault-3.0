// CinaVault Premium — responsive external-drive media scanner
use crate::db::MediaSource;
use crate::library_artifacts::{
    is_generated_chapter_image_path, is_sidecar_artwork_image, sidecar_poster_path_for_video,
};
use crate::AppState;
use std::collections::{BTreeSet, HashSet};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use tauri::State;
use walkdir::WalkDir;

static SCANNING: AtomicBool = AtomicBool::new(false);
static SCAN_TOTAL: AtomicU64 = AtomicU64::new(0);
static SCAN_CURRENT: AtomicU64 = AtomicU64::new(0);
static CANCEL_FLAG: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct ScanGuard;
impl Drop for ScanGuard {
    fn drop(&mut self) {
        SCANNING.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
struct ScanDirectoryReport {
    found: u64,
    added: u64,
    updated: u64,
    errors: Vec<String>,
}

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "ts", "m2ts", "vob",
    "ogv", "3gp", "divx", "rm", "rmvb", "asf",
];
const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "aac", "ogg", "wma", "wav", "m4a", "opus", "alac", "aiff",
];
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "bmp", "webp", "tiff", "svg"];

fn detect_media_type(ext: &str) -> Option<&'static str> {
    let ext = ext.to_ascii_lowercase();
    if VIDEO_EXTS.contains(&ext.as_str()) {
        Some("movie")
    } else if AUDIO_EXTS.contains(&ext.as_str()) {
        Some("music")
    } else {
        None
    }
}

fn has_adult_media_hint(value: &str) -> bool {
    let normalized = value
        .replace(['\\', '/', '_', '-', '.'], " ")
        .to_ascii_lowercase();
    [
        "adult",
        "porn",
        "xxx",
        "nsfw",
        "personal x",
        "x library",
        "vids x",
        "videos x",
        "erotic",
        "explicit",
        "mature",
        "adults only",
        "18+",
        "xxx rated",
        "x rated",
        "nc-17",
        "uncensored",
    ]
    .iter()
    .any(|hint| normalized.contains(hint))
}

fn scanned_media_type(source: &MediaSource, file_path: &str, detected: &str) -> String {
    if detected == "movie"
        && (source.source_type.eq_ignore_ascii_case("adult")
            || has_adult_media_hint(&source.name)
            || has_adult_media_hint(&source.path)
            || has_adult_media_hint(file_path))
    {
        "adult".to_string()
    } else {
        detected.to_string()
    }
}

fn should_index_path(path: &Path) -> bool {
    if is_generated_chapter_image_path(path) || is_sidecar_artwork_image(path) {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| !IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn title_from_filename(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Unknown".into())
        .replace('_', " ")
        .replace('.', " ")
}

fn normalize_source_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim().trim_matches('"');
    #[cfg(target_os = "windows")]
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return PathBuf::from(format!("{}\\", trimmed));
    }
    PathBuf::from(trimmed)
}

fn extract_embedded_title(file_path: &str) -> Option<String> {
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-show_entries",
        "format_tags=title:stream_tags=title",
        "-of",
        "default=nw=1:nk=1",
        file_path,
    ]);
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);

    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

fn source_report_json(
    source: &MediaSource,
    status: &str,
    found: u64,
    added: u64,
    updated: u64,
    errors: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "source_id": source.id,
        "name": source.name,
        "path": source.path,
        "enabled": source.enabled,
        "status": status,
        "found": found,
        "added": added,
        "updated": updated,
        "errors": errors,
    })
}

fn looks_like_media_directory(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    [
        "movie",
        "film",
        "cinema",
        "video",
        "tv",
        "television",
        "series",
        "show",
        "music",
        "audio",
        "media",
        "adult",
        "personal vids",
    ]
    .iter()
    .any(|keyword| name.contains(keyword))
}

fn discover_media_directories(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }

        // Check if root itself is a media directory or contains media files directly
        let root_has_media_files = std::fs::read_dir(root)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|value| value.to_str())
                    .and_then(detect_media_type)
                    .is_some()
            });

        if looks_like_media_directory(root) || root_has_media_files {
            found.insert(root.clone());
        }

        // Also check immediate subdirectories for media directories
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() && looks_like_media_directory(&path) {
                found.insert(path);
            }
        }
    }
    found.into_iter().collect()
}

fn platform_discovery_roots() -> Vec<PathBuf> {
    let mut roots = BTreeSet::new();

    #[cfg(target_os = "windows")]
    for drive in b'C'..=b'Z' {
        let path = PathBuf::from(format!("{}:\\", drive as char));
        if path.is_dir() {
            roots.insert(path);
        }
    }

    #[cfg(not(target_os = "windows"))]
    roots.insert(PathBuf::from("/"));

    if let Some(path) = dirs::home_dir() {
        roots.insert(path);
    }
    if let Some(path) = dirs::video_dir() {
        roots.insert(path);
    }
    if let Some(path) = dirs::audio_dir() {
        roots.insert(path);
    }
    roots.into_iter().collect()
}

fn discover_and_add_sources(
    db: &crate::db::Database,
    roots: &[PathBuf],
) -> Result<(Vec<String>, usize), String> {
    let candidates = discover_media_directories(roots);
    let existing = db
        .get_sources_data()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|source| source.path.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let mut paths = Vec::new();
    let mut added = 0;

    for path in candidates {
        let value = path.to_string_lossy().to_string();
        paths.push(value.clone());
        if existing.contains(&value.to_ascii_lowercase()) {
            continue;
        }

        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("Discovered Media")
            .to_string();
        db.add_source_data(&MediaSource {
            id: None,
            path: value,
            source_type: "folder".into(),
            name,
            enabled: true,
            last_scanned: None,
            item_count: 0,
        })
        .map_err(|error| error.to_string())?;
        added += 1;
    }

    Ok((paths, added))
}

#[tauri::command]
pub async fn discover_media_sources(
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let roots = platform_discovery_roots();
    let db = state.db.lock().map_err(|error| error.to_string())?;
    let (paths, added) = discover_and_add_sources(&db, &roots)?;
    Ok(serde_json::json!({
        "type": "source_discovery",
        "status": "success",
        "roots_checked": roots.len(),
        "discovered": paths.len(),
        "added": added,
        "existing": paths.len().saturating_sub(added),
        "paths": paths,
    }))
}

/// Files are written in batches of this size, each batch in a single
/// transaction with prepared statements (see `write_scan_batch`).
const SCAN_BATCH_SIZE: usize = 500;

/// Stream a source tree to the caller in batches instead of walking the
/// whole tree into one `Vec` first: memory stays bounded at one batch plus
/// the channel buffer, and progress counters advance while the walk runs.
/// Returns `(files_found, walk_errors)`.
fn walk_source_batches<F>(path: &Path, mut on_batch: F) -> Result<(u64, Vec<String>), String>
where
    F: FnMut(Vec<(String, String, u64)>) -> Result<(), String>,
{
    if !path.exists() {
        return Err(format!(
            "Source path does not exist or drive is offline: {}",
            path.display()
        ));
    }
    if !path.is_dir() {
        return Err(format!(
            "Source path is not a directory: {}",
            path.display()
        ));
    }

    let mut batch: Vec<(String, String, u64)> = Vec::with_capacity(SCAN_BATCH_SIZE);
    let mut errors = Vec::new();
    let mut found = 0u64;
    for entry in WalkDir::new(path).follow_links(false).into_iter() {
        if CANCEL_FLAG.load(Ordering::Relaxed) {
            break;
        }
        let entry = match entry {
            Ok(value) => value,
            Err(error) => {
                errors.push(format!("walk error: {error}"));
                continue;
            }
        };
        let current_path = entry.path();
        if !entry.file_type().is_file() || !should_index_path(current_path) {
            continue;
        }
        let Some(extension) = current_path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(media_type) = detect_media_type(extension) else {
            continue;
        };

        match entry.metadata() {
            Ok(metadata) => {
                batch.push((
                    current_path.to_string_lossy().to_string(),
                    media_type.to_string(),
                    metadata.len(),
                ));
                found += 1;
                if batch.len() >= SCAN_BATCH_SIZE {
                    on_batch(std::mem::take(&mut batch))?;
                }
            }
            Err(error) => errors.push(format!(
                "metadata error for {}: {error}",
                current_path.display()
            )),
        }
    }
    if !batch.is_empty() {
        on_batch(batch)?;
    }
    Ok((found, errors))
}

/// Write one batch of scanned files in a single transaction.
///
/// One prepared `INSERT ... ON CONFLICT(file_path) DO UPDATE` carries the
/// sidecar poster and preserves a non-empty stored poster in SQL, so the
/// old per-file `SELECT poster_path` round trip is gone; one batched
/// `IN (...)` lookup per batch is all that is needed to tell added rows
/// from updated rows. Returns `(added, updated, errors)`.
fn write_scan_batch(
    db: &mut crate::db::Database,
    source: &MediaSource,
    files: &[(String, String, u64)],
    now: &str,
) -> Result<(u64, u64, Vec<String>), String> {
    if files.is_empty() {
        return Ok((0, 0, Vec::new()));
    }
    let tx = db.conn.transaction().map_err(|error| error.to_string())?;

    let mut existing: HashSet<String> = HashSet::with_capacity(files.len());
    {
        let placeholders = files.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT file_path FROM media_items WHERE file_path IN ({placeholders})");
        let mut statement = tx.prepare(&sql).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(
                rusqlite::params_from_iter(files.iter().map(|file| &file.0)),
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?;
        for path in rows.flatten() {
            existing.insert(path);
        }
    }

    let mut added = 0u64;
    let mut updated = 0u64;
    let mut errors = Vec::new();
    {
        let mut upsert = tx
            .prepare(
                "INSERT INTO media_items (title, file_path, media_type, file_size, source_id, poster_path, date_added) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(file_path) DO UPDATE SET \
                     title = excluded.title, \
                     media_type = excluded.media_type, \
                     file_size = excluded.file_size, \
                     source_id = excluded.source_id, \
                     poster_path = CASE \
                         WHEN (media_items.poster_path IS NULL OR trim(media_items.poster_path) = '') \
                             AND excluded.poster_path IS NOT NULL \
                             AND trim(excluded.poster_path) <> '' \
                         THEN excluded.poster_path \
                         ELSE media_items.poster_path \
                     END",
            )
            .map_err(|error| error.to_string())?;
        for (file_path, media_type, file_size) in files {
            if CANCEL_FLAG.load(Ordering::Relaxed) {
                break;
            }
            SCAN_CURRENT.fetch_add(1, Ordering::Relaxed);
            let poster_path = sidecar_poster_path_for_video(Path::new(file_path))
                .map(|path| path.to_string_lossy().to_string());
            let title = title_from_filename(Path::new(file_path));
            let result = upsert.execute(rusqlite::params![
                title,
                file_path,
                scanned_media_type(source, file_path, media_type),
                *file_size as i64,
                source.id,
                poster_path,
                now,
            ]);
            match result {
                Ok(_) => {
                    if existing.contains(file_path) {
                        updated += 1;
                    } else {
                        added += 1;
                    }
                }
                Err(error) => {
                    errors.push(format!("library upsert failed for {file_path}: {error}"))
                }
            }
        }
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok((added, updated, errors))
}

fn update_source_status(
    state: &State<AppState>,
    source: &MediaSource,
    now: &str,
    found: u64,
) -> Result<(), String> {
    let db = state.db.lock().map_err(|error| error.to_string())?;
    db.conn
        .execute(
            "UPDATE media_sources SET last_scanned = ?1, item_count = ?2 WHERE id = ?3",
            rusqlite::params![now, found as i64, source.id],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn scan_directory(
    state: &State<AppState>,
    source: &MediaSource,
) -> Result<ScanDirectoryReport, String> {
    let path = normalize_source_path(&source.path);
    let now = chrono::Utc::now().to_rfc3339();
    let mut report = ScanDirectoryReport::default();

    let (found, walk_errors) = walk_source_batches(&path, |batch| {
        let mut db = state.db.lock().map_err(|error| error.to_string())?;
        let (added, updated, errors) = write_scan_batch(&mut db, source, &batch, &now)?;
        report.added += added;
        report.updated += updated;
        report.errors.extend(errors);
        SCAN_TOTAL.fetch_add(batch.len() as u64, Ordering::Relaxed);
        Ok(())
    })?;
    report.found = found;
    report.errors.extend(walk_errors);

    if let Err(error) = update_source_status(state, source, &now, report.found) {
        report
            .errors
            .push(format!("source status update failed: {error}"));
    }

    Ok(report)
}

#[tauri::command]
pub async fn scan_sources(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    if SCANNING.swap(true, Ordering::Relaxed) {
        return Err("Scan already in progress".into());
    }

    let _guard = ScanGuard;
    CANCEL_FLAG.store(false, Ordering::Relaxed);
    SCAN_CURRENT.store(0, Ordering::Relaxed);
    SCAN_TOTAL.store(0, Ordering::Relaxed);

    let sources = {
        let db = state.db.lock().map_err(|error| error.to_string())?;
        db.get_sources_data().map_err(|error| error.to_string())?
    };
    let enabled = sources.iter().filter(|source| source.enabled).count() as u64;
    let now = chrono::Utc::now().to_rfc3339();
    let mut totals = ScanDirectoryReport::default();
    let mut scanned = 0u64;
    let mut failed = 0u64;
    let mut skipped = 0u64;
    let mut reports = Vec::new();

    // Walk enabled sources in parallel (the walk is I/O-bound) while a
    // single thread owns every DB write: each worker streams its files in
    // bounded batches over a channel, and this thread writes each batch in
    // one transaction. Writes stay serialized behind the one SQLite
    // connection, so parallel writers would only serialize on the lock.
    let mut per_source: Vec<ScanDirectoryReport> = (0..sources.len())
        .map(|_| ScanDirectoryReport::default())
        .collect();
    let mut walk_failures: Vec<Option<String>> = (0..sources.len()).map(|_| None).collect();
    let enabled_indexes: Vec<usize> = sources
        .iter()
        .enumerate()
        .filter(|(_, source)| source.enabled)
        .map(|(index, _)| index)
        .collect();

    if !CANCEL_FLAG.load(Ordering::Relaxed) && !enabled_indexes.is_empty() {
        let (batch_tx, batch_rx) = mpsc::sync_channel::<(usize, Vec<(String, String, u64)>)>(2);
        let outcomes = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for &index in &enabled_indexes {
                let source = &sources[index];
                let path = normalize_source_path(&source.path);
                let sender = batch_tx.clone();
                handles.push(scope.spawn(move || {
                    walk_source_batches(&path, |batch| {
                        sender
                            .send((index, batch))
                            .map_err(|error| format!("scan batch channel closed: {error}"))
                    })
                }));
            }
            drop(batch_tx);
            for (index, batch) in batch_rx {
                // On cancel, keep draining (without writing) so workers
                // blocked on a full channel can finish and drop their
                // senders; breaking out here would hang the scope join.
                if CANCEL_FLAG.load(Ordering::Relaxed) {
                    continue;
                }
                let source = &sources[index];
                let write = match state.db.lock() {
                    Ok(mut db) => write_scan_batch(&mut db, source, &batch, &now),
                    Err(error) => Err(error.to_string()),
                };
                match write {
                    Ok((added, updated, errors)) => {
                        per_source[index].added += added;
                        per_source[index].updated += updated;
                        per_source[index].errors.extend(errors);
                        SCAN_TOTAL.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    }
                    Err(error) => {
                        per_source[index]
                            .errors
                            .push(format!("batch write failed: {error}"));
                    }
                }
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .map_err(|_| "scan worker panicked".to_string())
                })
                .collect::<Vec<_>>()
        });
        for (position, &index) in enabled_indexes.iter().enumerate() {
            match &outcomes[position] {
                Ok(Ok((found, walk_errors))) => {
                    per_source[index].found = *found;
                    per_source[index].errors.extend(walk_errors.iter().cloned());
                }
                Ok(Err(error)) => {
                    walk_failures[index] = Some(error.clone());
                }
                Err(error) => {
                    walk_failures[index] = Some(error.clone());
                }
            }
        }
        for &index in &enabled_indexes {
            if walk_failures[index].is_none() {
                let source = &sources[index];
                if let Err(error) =
                    update_source_status(&state, source, &now, per_source[index].found)
                {
                    per_source[index]
                        .errors
                        .push(format!("source status update failed: {error}"));
                }
            }
        }
    }

    for (index, source) in sources.iter().enumerate() {
        if CANCEL_FLAG.load(Ordering::Relaxed) {
            break;
        }
        if !source.enabled {
            skipped += 1;
            reports.push(source_report_json(source, "disabled", 0, 0, 0, &[]));
            continue;
        }
        if let Some(error) = &walk_failures[index] {
            failed += 1;
            totals.errors.push(format!("{}: {error}", source.name));
            reports.push(source_report_json(
                source,
                "failed",
                0,
                0,
                0,
                std::slice::from_ref(error),
            ));
            continue;
        }
        let report = &per_source[index];
        scanned += 1;
        totals.found += report.found;
        totals.added += report.added;
        totals.updated += report.updated;
        totals.errors.extend(
            report
                .errors
                .iter()
                .map(|error| format!("{}: {error}", source.name)),
        );
        reports.push(source_report_json(
            source,
            if report.errors.is_empty() {
                "success"
            } else {
                "partial"
            },
            report.found,
            report.added,
            report.updated,
            &report.errors,
        ));
    }

    let status = if failed == 0 && totals.errors.is_empty() {
        "success"
    } else if scanned > 0 {
        "partial"
    } else {
        "failed"
    };

    Ok(serde_json::json!({
        "status": status,
        "total_found": totals.found,
        "total_added": totals.added,
        "total_updated": totals.updated,
        "sources_total": sources.len(),
        "sources_enabled": enabled,
        "sources_scanned": scanned,
        "sources_failed": failed,
        "sources_skipped_disabled": skipped,
        "errors": totals.errors,
        "source_reports": reports,
    }))
}

#[tauri::command]
pub async fn scan_single_source(
    state: State<'_, AppState>,
    source_id: i64,
) -> Result<serde_json::Value, String> {
    if SCANNING.swap(true, Ordering::Relaxed) {
        return Err("Scan already in progress".into());
    }

    let _guard = ScanGuard;
    CANCEL_FLAG.store(false, Ordering::Relaxed);
    SCAN_CURRENT.store(0, Ordering::Relaxed);

    let source = {
        let db = state.db.lock().map_err(|error| error.to_string())?;
        db.get_sources_data()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|source| source.id == Some(source_id))
            .ok_or("Source not found")?
    };
    if !source.enabled {
        return Err("Source is disabled".into());
    }

    let report = scan_directory(&state, &source)?;
    Ok(serde_json::json!({
        "status": if report.errors.is_empty() {
            "success"
        } else {
            "partial"
        },
        "total_found": report.found,
        "total_added": report.added,
        "total_updated": report.updated,
        "errors": report.errors,
    }))
}

#[tauri::command]
pub fn get_scan_progress() -> serde_json::Value {
    serde_json::json!({
        "scanning": SCANNING.load(Ordering::Relaxed),
        "total": SCAN_TOTAL.load(Ordering::Relaxed),
        "current": SCAN_CURRENT.load(Ordering::Relaxed),
    })
}

#[tauri::command]
pub fn cancel_scan() -> Result<(), String> {
    CANCEL_FLAG.store(true, Ordering::Relaxed);
    Ok(())
}

/// ffprobe is only worth spawning when the stored title cannot be trusted:
/// empty, "unknown", a bare timestamp, an underscore-joined filename, or a
/// string that is only a release-quality marker.
fn title_needs_embedded_probe(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        return true;
    }
    if trimmed.contains('_') {
        return true;
    }
    let compact: String = trimmed
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    if !compact.is_empty()
        && (8..=14).contains(&compact.len())
        && compact.bytes().all(|byte| byte.is_ascii_digit())
    {
        return true;
    }
    const RELEASE_TOKENS: &[&str] = &[
        "480p", "720p", "1080p", "2160p", "x264", "x265", "webrip", "bluray",
    ];
    let lower = trimmed.to_ascii_lowercase();
    RELEASE_TOKENS.iter().any(|token| lower.contains(token))
}

/// Maximum concurrent ffprobe processes while applying embedded titles.
const EMBEDDED_TITLE_WORKERS: usize = 4;

#[tauri::command]
pub async fn apply_embedded_titles(
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let rows: Vec<(i64, String, String)> = {
        let db = state.db.lock().map_err(|error| error.to_string())?;
        let mut statement = db
            .conn
            .prepare("SELECT id, file_path, title FROM media_items ORDER BY id")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|error| error.to_string())?;
        rows.filter_map(Result::ok).collect()
    };

    // Only files whose stored title is missing or low-quality are probed;
    // a good title is never overwritten by an ffprobe round trip.
    let candidates: Vec<(i64, String, String)> = rows
        .into_iter()
        .filter(|(_, _, title)| title_needs_embedded_probe(title))
        .collect();
    let checked = candidates.len() as u64;
    let skipped_good_titles = {
        let db = state.db.lock().map_err(|error| error.to_string())?;
        db.conn
            .query_row("SELECT COUNT(*) FROM media_items", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| error.to_string())?
            .saturating_sub(checked as i64) as u64
    };
    let missing_files = candidates
        .iter()
        .filter(|(_, file_path, _)| !Path::new(file_path).exists())
        .count() as u64;

    // Bounded concurrency: at most EMBEDDED_TITLE_WORKERS ffprobe processes
    // at once, each worker owning one chunk of the candidate list.
    let (update_tx, update_rx) = mpsc::channel::<(i64, String)>();
    let chunk_size = candidates.len().div_ceil(EMBEDDED_TITLE_WORKERS).max(1);
    let updates = std::thread::scope(|scope| {
        for chunk in candidates.chunks(chunk_size) {
            let sender = update_tx.clone();
            scope.spawn(move || {
                for (id, file_path, current_title) in chunk {
                    if !Path::new(file_path).exists() {
                        continue;
                    }
                    let Some(title) = extract_embedded_title(file_path) else {
                        continue;
                    };
                    let title = title.trim().to_string();
                    if title.is_empty() || title.eq_ignore_ascii_case(current_title) {
                        continue;
                    }
                    if sender.send((*id, title)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(update_tx);
        let mut updates: Vec<(i64, String)> = Vec::new();
        for update in update_rx {
            updates.push(update);
        }
        updates
    });

    // One transaction for all title updates.
    let updated = {
        let mut db = state.db.lock().map_err(|error| error.to_string())?;
        let tx = db.conn.transaction().map_err(|error| error.to_string())?;
        {
            let mut statement = tx
                .prepare("UPDATE media_items SET title = ?1 WHERE id = ?2")
                .map_err(|error| error.to_string())?;
            for (id, title) in &updates {
                statement
                    .execute(rusqlite::params![title, id])
                    .map_err(|error| error.to_string())?;
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        updates.len() as u64
    };

    Ok(serde_json::json!({
        "checked": checked,
        "updated": updated,
        "missing_files": missing_files,
        "skipped_good_titles": skipped_good_titles,
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        discover_and_add_sources, scanned_media_type, should_index_path,
        title_needs_embedded_probe, walk_source_batches, write_scan_batch,
    };
    use crate::db::{Database, MediaSource};
    use std::path::{Path, PathBuf};

    #[test]
    fn media_filter_excludes_artwork() {
        assert!(should_index_path(Path::new("movie.mkv")));
        assert!(!should_index_path(Path::new("poster.jpg")));
    }

    #[test]
    fn missing_drive_reports_clear_error() {
        let error =
            walk_source_batches(Path::new("/path/that/does/not/exist"), |_| Ok(())).unwrap_err();
        assert!(error.contains("offline") || error.contains("does not exist"));
    }

    #[test]
    fn adult_sources_and_paths_are_labeled_at_ingestion() {
        let source = MediaSource {
            id: Some(1),
            name: "Adult Library".to_string(),
            path: r"D:\\Media\\Adult".to_string(),
            source_type: "local".to_string(),
            enabled: true,
            last_scanned: None,
            item_count: 0,
        };
        assert_eq!(
            scanned_media_type(&source, r"D:\\Media\\Adult\\scene.mkv", "movie"),
            "adult"
        );

        let standard = MediaSource {
            id: Some(2),
            name: "Movies".to_string(),
            path: r"D:\\Movies".to_string(),
            source_type: "local".to_string(),
            enabled: true,
            last_scanned: None,
            item_count: 0,
        };
        assert_eq!(
            scanned_media_type(&standard, r"D:\\Movies\\Feature.mkv", "movie"),
            "movie"
        );
    }

    #[test]
    fn discovery_adds_real_database_sources_from_media_directories() {
        let root =
            std::env::temp_dir().join(format!("cinavault-source-discovery-{}", std::process::id()));
        let movies = root.join("Movies");
        std::fs::create_dir_all(&movies).expect("create test media directory");
        std::fs::write(movies.join("Feature.mkv"), b"test media").expect("create test media file");

        let database = Database::new(":memory:").expect("create in-memory database");
        let (paths, added) = discover_and_add_sources(&database, &[PathBuf::from(&root)])
            .expect("discover media sources");
        let sources = database
            .get_sources_data()
            .expect("read discovered sources");

        assert_eq!(added, 1);
        assert_eq!(paths, vec![movies.to_string_lossy().to_string()]);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].path, movies.to_string_lossy());

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn batched_upsert_counts_adds_then_updates_and_preserves_posters() {
        let mut database = Database::new(":memory:").expect("create in-memory database");
        let source = MediaSource {
            id: Some(1),
            path: "/media".to_string(),
            source_type: "folder".into(),
            name: "Movies".into(),
            enabled: true,
            last_scanned: None,
            item_count: 0,
        };
        database
            .add_source_data(&source)
            .expect("insert test source");
        let files = vec![
            ("/media/Feature.mkv".to_string(), "movie".to_string(), 42u64),
            ("/media/Short.mp4".to_string(), "movie".to_string(), 7u64),
        ];
        let (added, updated, errors) =
            write_scan_batch(&mut database, &source, &files, "2026-11-30T00:00:00Z")
                .expect("first batch writes");
        assert_eq!((added, updated), (2, 0));
        assert!(errors.is_empty());

        // A stored poster must survive a rescan whose sidecar is absent.
        database
            .conn
            .execute(
                "UPDATE media_items SET poster_path = '/media/kept.jpg' WHERE file_path = '/media/Feature.mkv'",
                [],
            )
            .expect("set stored poster");
        let (added, updated, errors) =
            write_scan_batch(&mut database, &source, &files, "2026-11-30T00:00:00Z")
                .expect("second batch writes");
        assert_eq!((added, updated), (0, 2));
        assert!(errors.is_empty());
        let poster: String = database
            .conn
            .query_row(
                "SELECT poster_path FROM media_items WHERE file_path = '/media/Feature.mkv'",
                [],
                |row| row.get(0),
            )
            .expect("read preserved poster");
        assert_eq!(poster, "/media/kept.jpg");
    }

    #[test]
    fn embedded_probe_filter_only_flags_missing_or_low_quality_titles() {
        assert!(title_needs_embedded_probe(""));
        assert!(title_needs_embedded_probe("Unknown"));
        assert!(title_needs_embedded_probe("202611301200"));
        assert!(title_needs_embedded_probe("my_movie_file"));
        assert!(title_needs_embedded_probe("Feature 1080p"));
        assert!(!title_needs_embedded_probe("The Matrix"));
        assert!(!title_needs_embedded_probe("Dune (2021)"));
    }
}
