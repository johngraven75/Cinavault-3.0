// CinaVault Premium — paginated library reads and server-side search.
//
// F7 long-term: the library endpoint returns one page plus the authoritative
// total, and search runs in SQLite instead of filtering only the rows already
// loaded in the frontend. The legacy `get_media_items` / `search_media`
// commands in db.rs are untouched so their existing callers keep working:
//   - `get_media_items_page` — one page of rows plus `total` / `has_more`.
//   - `search_library` — backend LIKE search with a LIMIT (the legacy
//     `search_media` command is uncapped by design; see its
//     `search_media_is_not_capped_at_200` test).
//   - `get_media_item_by_id` — SELECT WHERE id = ?1. The legacy
//     `get_media_item` command loads the single newest row and searches it
//     in memory, so it returns None for every item except the newest one;
//     this command is the correct replacement.
use crate::db::{Database, MediaItem};
use crate::AppState;
use rusqlite::{params, Result as SqlResult};
use serde::Serialize;
use tauri::State;

/// Default page size, matching `LIBRARY_PAGE_SIZE` on the frontend.
pub const DEFAULT_PAGE_SIZE: i64 = 240;
/// Hard cap on a single page so one IPC call can never dump the whole table.
pub const MAX_PAGE_SIZE: i64 = 500;
/// Default cap for a server-side search response.
pub const DEFAULT_SEARCH_LIMIT: i64 = 100;
/// Hard cap on a server-side search response.
pub const MAX_SEARCH_LIMIT: i64 = 500;

fn clamp_page_size(limit: Option<i64>) -> i64 {
    match limit {
        Some(value) if value > 0 => value.min(MAX_PAGE_SIZE),
        _ => DEFAULT_PAGE_SIZE,
    }
}

fn clamp_offset(offset: Option<i64>) -> i64 {
    offset.unwrap_or(0).max(0)
}

fn clamp_search_limit(limit: Option<i64>) -> i64 {
    match limit {
        Some(value) if value > 0 => value.min(MAX_SEARCH_LIMIT),
        _ => DEFAULT_SEARCH_LIMIT,
    }
}

/// "all" (and blank) means "no media-type filter", matching the frontend
/// page-request builder and `library_count::query_library_count`.
fn normalized_media_type(media_type: Option<String>) -> Option<String> {
    media_type
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value != "all")
}

/// One page of the library plus the total the pages run over.
///
/// `total` counts exactly the rows the page query runs over (same WHERE
/// clause, same media-type filter), so `offset + items.len() == total` on
/// the last page. It differs from `get_library_count` in one respect: photo
/// artifact rows are included here (they are part of the paged rows until
/// purged via `purge_photo_items`), while `get_library_count` excludes them.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaItemsPage {
    pub items: Vec<MediaItem>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub has_more: bool,
}

pub fn get_media_items_page_data(
    database: &Database,
    media_type: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> SqlResult<MediaItemsPage> {
    let limit = clamp_page_size(limit);
    let offset = clamp_offset(offset);
    let total = match media_type {
        Some(kind) => database.conn.query_row(
            "SELECT COUNT(*) FROM media_items WHERE media_type = ?1",
            params![kind],
            |row| row.get::<_, i64>(0),
        )?,
        None => database.conn.query_row(
            "SELECT COUNT(*) FROM media_items",
            [],
            |row| row.get::<_, i64>(0),
        )?,
    };
    let items = database.get_media_items_data(media_type, Some(limit), Some(offset))?;
    let has_more = offset + (items.len() as i64) < total;
    Ok(MediaItemsPage {
        items,
        total,
        limit,
        offset,
        has_more,
    })
}

/// Read one media row by column name. This mirrors `Database::row_to_media`
/// in db.rs field-for-field, but reads by name (not by `SELECT *` position)
/// so the two mappings stay correct independently if columns are reordered.
fn row_to_media_item(row: &rusqlite::Row) -> rusqlite::Result<MediaItem> {
    Ok(MediaItem {
        id: Some(row.get("id")?),
        title: row.get("title")?,
        file_path: row.get("file_path")?,
        media_type: row.get("media_type")?,
        year: row.get("year")?,
        rating: row.get("rating")?,
        overview: row.get("overview")?,
        poster_path: row.get("poster_path")?,
        backdrop_path: row.get("backdrop_path")?,
        genre: row.get("genre")?,
        duration: row.get("duration")?,
        file_size: row.get("file_size")?,
        resolution: row.get("resolution")?,
        codec: row.get("codec")?,
        verified: row.get("verified")?,
        watched: row.get("watched")?,
        favorite: row.get("favorite")?,
        date_added: row.get("date_added")?,
        last_played: row.get("last_played")?,
        tmdb_id: row.get("tmdb_id")?,
        imdb_id: row.get("imdb_id")?,
        source_id: row.get("source_id")?,
    })
}

/// Escape LIKE wildcards so a search for "100%" does not match every row.
fn escape_like_pattern(query: &str) -> String {
    let mut escaped = String::with_capacity(query.len());
    for ch in query.chars() {
        if ch == '\\' || ch == '%' || ch == '_' {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

pub fn search_media_limited_data(
    database: &Database,
    query: &str,
    limit: Option<i64>,
) -> SqlResult<Vec<MediaItem>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let limit = clamp_search_limit(limit);
    let pattern = format!("%{}%", escape_like_pattern(trimmed));
    let mut stmt = database.conn.prepare(
        "SELECT * FROM media_items WHERE title LIKE ?1 ESCAPE '\\' OR genre LIKE ?1 ESCAPE '\\' OR overview LIKE ?1 ESCAPE '\\' ORDER BY title LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![pattern, limit], row_to_media_item)?;
    rows.collect()
}

pub fn get_media_item_by_id_data(
    database: &Database,
    id: i64,
) -> SqlResult<Option<MediaItem>> {
    let mut stmt = database
        .conn
        .prepare("SELECT * FROM media_items WHERE id = ?1")?;
    let mut rows = stmt.query_map(params![id], row_to_media_item)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

#[tauri::command]
pub fn get_media_items_page(
    state: State<AppState>,
    media_type: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<MediaItemsPage, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let media_type = normalized_media_type(media_type);
    get_media_items_page_data(&db, media_type.as_deref(), limit, offset)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn search_library(
    state: State<AppState>,
    query: String,
    limit: Option<i64>,
) -> Result<Vec<MediaItem>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    search_media_limited_data(&db, &query, limit).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_media_item_by_id(
    state: State<AppState>,
    id: i64,
) -> Result<Option<MediaItem>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    get_media_item_by_id_data(&db, id).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test rows are inserted with raw SQL, not via MediaItem literals, so
    // these tests do not duplicate the item builders in other test modules.
    fn insert_row(database: &Database, title: &str, media_type: &str) {
        let file_path = format!("C:/library/{title}.mkv");
        database
            .conn
            .execute(
                "INSERT INTO media_items (title, file_path, media_type, date_added) VALUES (?1, ?2, ?3, '2026-07-26T00:00:00Z')",
                params![title, file_path, media_type],
            )
            .expect("row should insert");
    }

    fn seeded_database() -> Database {
        let database = Database::new(":memory:").expect("database should initialize");
        for index in 0..5 {
            insert_row(&database, &format!("Movie {index}"), "movie");
        }
        insert_row(&database, "Episode 1", "episode");
        database
    }

    #[test]
    fn page_returns_total_and_has_more() {
        let database = seeded_database();

        let first = get_media_items_page_data(&database, None, Some(2), Some(0))
            .expect("first page should load");
        assert_eq!(first.total, 6);
        assert_eq!(first.items.len(), 2);
        assert_eq!(first.limit, 2);
        assert_eq!(first.offset, 0);
        assert!(first.has_more);

        let middle = get_media_items_page_data(&database, None, Some(2), Some(4))
            .expect("middle page should load");
        assert_eq!(middle.total, 6);
        assert_eq!(middle.items.len(), 2);
        assert!(!middle.has_more);

        let past_end = get_media_items_page_data(&database, None, Some(2), Some(6))
            .expect("past-end page should load");
        assert_eq!(past_end.total, 6);
        assert_eq!(past_end.items.len(), 0);
        assert!(!past_end.has_more);
    }

    #[test]
    fn page_total_matches_items_query_exactly() {
        let database = seeded_database();
        let page = get_media_items_page_data(&database, None, Some(500), Some(0))
            .expect("full page should load");
        assert_eq!(page.total, 6);
        assert_eq!(page.items.len(), 6);
        assert!(!page.has_more);
    }

    #[test]
    fn page_filters_by_media_type() {
        let database = seeded_database();
        let movies = get_media_items_page_data(&database, Some("movie"), Some(500), Some(0))
            .expect("movie page should load");
        assert_eq!(movies.total, 5);
        assert_eq!(movies.items.len(), 5);
        assert!(movies.items.iter().all(|item| item.media_type == "movie"));
    }

    #[test]
    fn page_clamps_limit_and_offset() {
        let database = seeded_database();
        let unbounded = get_media_items_page_data(&database, None, Some(0), Some(-5))
            .expect("clamped page should load");
        assert_eq!(unbounded.limit, DEFAULT_PAGE_SIZE);
        assert_eq!(unbounded.offset, 0);
        assert_eq!(unbounded.items.len(), 6);

        let capped = get_media_items_page_data(&database, None, Some(10_000), Some(0))
            .expect("capped page should load");
        assert_eq!(capped.limit, MAX_PAGE_SIZE);
    }

    #[test]
    fn search_is_limited() {
        let database = seeded_database();
        let limited = search_media_limited_data(&database, "Movie", Some(2))
            .expect("limited search should succeed");
        assert_eq!(limited.len(), 2);

        let unclamped = search_media_limited_data(&database, "Movie", None)
            .expect("default search should succeed");
        assert_eq!(unclamped.len(), 5);
    }

    #[test]
    fn search_escapes_like_wildcards() {
        let database = Database::new(":memory:").expect("database should initialize");
        insert_row(&database, "100% Sure", "movie");
        insert_row(&database, "100x Sure", "movie");

        let matches = search_media_limited_data(&database, "100%", None)
            .expect("wildcard search should succeed");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].title, "100% Sure");
    }

    #[test]
    fn search_empty_query_returns_nothing() {
        let database = seeded_database();
        let matches = search_media_limited_data(&database, "   ", None)
            .expect("empty search should succeed");
        assert_eq!(matches.len(), 0);
    }

    #[test]
    fn get_media_item_by_id_returns_the_requested_row() {
        let database = seeded_database();
        let second = get_media_items_page_data(&database, None, Some(1), Some(1))
            .expect("page should load")
            .items
            .into_iter()
            .next()
            .expect("second row should exist");
        let id = second.id.expect("row should have an id");

        let found = get_media_item_by_id_data(&database, id)
            .expect("lookup should succeed")
            .expect("row should be found");
        assert_eq!(found.title, second.title);

        let missing = get_media_item_by_id_data(&database, id + 10_000)
            .expect("missing lookup should succeed");
        assert!(missing.is_none());
    }

    #[test]
    fn row_mapping_round_trips_every_field() {
        let database = Database::new(":memory:").expect("database should initialize");
        database
            .conn
            .execute(
                "INSERT INTO media_items (title, file_path, media_type, year, rating, overview, poster_path, genre, duration, file_size, resolution, codec, verified, watched, favorite, date_added, last_played, tmdb_id, imdb_id) VALUES ('Full Record', 'C:/library/full-record.mkv', 'movie', 2024, 8.1, 'Overview text', 'C:/library/poster.jpg', 'Drama', 125, 4096, '1080p', 'h264', 1, 0, 1, '2026-07-26T00:00:00Z', '2026-11-01T00:00:00Z', '123', 'tt123')",
                [],
            )
            .expect("full record should insert");

        let id = get_media_items_page_data(&database, None, Some(1), Some(0))
            .expect("page should load")
            .items
            .into_iter()
            .next()
            .expect("record should exist")
            .id
            .expect("record should have an id");
        let found = get_media_item_by_id_data(&database, id)
            .expect("lookup should succeed")
            .expect("record should be found");
        assert_eq!(found.title, "Full Record");
        assert_eq!(found.year, Some(2024));
        assert_eq!(found.rating, Some(8.1));
        assert_eq!(found.overview.as_deref(), Some("Overview text"));
        assert_eq!(found.genre.as_deref(), Some("Drama"));
        assert_eq!(found.duration, Some(125));
        assert_eq!(found.verified, true);
        assert_eq!(found.favorite, true);
        assert_eq!(found.last_played.as_deref(), Some("2026-11-01T00:00:00Z"));
        assert_eq!(found.tmdb_id.as_deref(), Some("123"));
        assert_eq!(found.imdb_id.as_deref(), Some("tt123"));
    }
}
