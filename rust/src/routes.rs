//! All addresses of the API.
use crate::db::db;
use crate::http::{code, json, ok, Req, Res, Routes};
use crate::json::J;
use crate::{accounts, auth, cfg, collections, covers, info, items, libraries, playback, settings, share, stats, stream, users, warn};
use axum::http::Method;
use serde_json::json;

async fn status(_: Req) -> Res {
    let is_init = users::has_root()?;
    let s = settings::server();
    let mut out = json!({
        "app": "audiobookshelf", "serverVersion": cfg::VERSION, "isInit": is_init, "language": s.g("language"), "authMethods": s.g("authActiveAuthMethods"), "authFormData": settings::auth_form_data()
    });
    if !is_init {
        out["ConfigPath"] = cfg::cfg().config.as_str().into();
        out["MetadataPath"] = cfg::cfg().metadata.as_str().into();
    }
    json(out)
}

/// The first user, on the first visit
async fn init(req: Req) -> Res {
    let root = req.body.g("newRoot");
    if users::has_root()? || !root.is_object() {
        return code(500);
    }
    info!("[Server] Initializing new server");
    let password = root.s("password");
    let hash = if password.is_empty() {
        warn!("[Server] Creating root user with no password");
        String::new()
    } else {
        auth::hash_password(password)?
    };
    users::create_root(root.opt("username").unwrap_or("root"), &hash)?;
    ok()
}

async fn ping(_: Req) -> Res {
    json(json!({ "success": true }))
}

async fn healthcheck(_: Req) -> Res {
    db().count("SELECT 1", vec![])?;
    code(200)
}

pub fn all() -> Routes {
    let mut r = Routes::default();
    let get = Method::GET;
    r.open(get.clone(), "/status", status);
    r.open(get.clone(), "/ping", ping);
    r.open(get.clone(), "/healthcheck", healthcheck);
    r.open(Method::POST, "/init", init);
    r.open(Method::POST, "/login", auth::login);
    r.open(Method::POST, "/logout", auth::logout);
    r.open(Method::POST, "/auth/refresh", auth::refresh);
    r.open(get.clone(), "/auth/openid", auth::openid_start);
    r.open(get.clone(), "/auth/openid/callback", auth::openid_callback);
    r.get("/auth/openid/config", auth::openid_config);

    r.open(get.clone(), "/hls/:stream/:file", stream::get_piece);
    r.open(get.clone(), "/public/share/:slug", share::open);
    r.open(get.clone(), "/public/share/:slug/track/:index", share::track);
    r.open(get.clone(), "/public/share/:slug/cover", share::cover);
    r.open(get.clone(), "/public/share/:slug/download", share::download);
    r.open(Method::PATCH, "/public/share/:slug/progress", share::progress);
    r.open(get.clone(), "/public/session/:id/track/:index", playback::track);

    r.post("/api/libraries", libraries::create);
    r.get("/api/libraries", libraries::list);
    r.post("/api/libraries/order", libraries::reorder);
    r.get("/api/libraries/:id", libraries::one);
    r.patch("/api/libraries/:id", libraries::update);
    r.delete("/api/libraries/:id", libraries::delete);
    r.get("/api/libraries/:id/items", libraries::items);
    r.delete("/api/libraries/:id/issues", libraries::remove_issues);
    r.get("/api/libraries/:id/episode-downloads", libraries::download_queue);
    r.get("/api/libraries/:id/series", libraries::series);
    r.get("/api/libraries/:id/series/:seriesId", libraries::one_series);
    r.get("/api/libraries/:id/collections", libraries::collections);
    r.get("/api/libraries/:id/playlists", libraries::playlists);
    r.get("/api/libraries/:id/personalized", libraries::personalized);
    r.get("/api/libraries/:id/filterdata", libraries::filter_data);
    r.get("/api/libraries/:id/search", libraries::search);
    r.get("/api/libraries/:id/stats", libraries::stats);
    r.get("/api/libraries/:id/authors", libraries::authors);
    r.get("/api/libraries/:id/narrators", libraries::narrators);
    r.patch("/api/libraries/:id/narrators/:narratorId", libraries::update_narrator);
    r.delete("/api/libraries/:id/narrators/:narratorId", libraries::remove_narrator);
    r.get("/api/libraries/:id/matchall", libraries::match_all);
    r.post("/api/libraries/:id/scan", libraries::start_scan);
    r.get("/api/libraries/:id/recent-episodes", libraries::recent_episodes);
    r.get("/api/libraries/:id/opml", libraries::opml);
    r.post("/api/libraries/:id/remove-metadata", libraries::remove_metadata_files);
    r.get("/api/libraries/:id/podcast-titles", libraries::podcast_titles);
    r.get("/api/libraries/:id/download", libraries::download);

    r.post("/api/items/batch/delete", items::batch_delete);
    r.post("/api/items/batch/update", items::batch_update);
    r.post("/api/items/batch/get", items::batch_get);
    r.post("/api/items/batch/quickmatch", items::batch_quick_match);
    r.post("/api/items/batch/scan", items::batch_scan);
    r.get("/api/items/:id", items::one);
    r.delete("/api/items/:id", items::delete);
    r.get("/api/items/:id/download", items::download);
    r.patch("/api/items/:id/media", items::update_media);
    r.open(get.clone(), "/api/items/:id/cover", covers::get_cover);
    r.post("/api/items/:id/cover", items::upload_cover);
    r.patch("/api/items/:id/cover", items::update_cover);
    r.delete("/api/items/:id/cover", items::remove_cover);
    r.post("/api/items/:id/match", items::quick_match);
    r.post("/api/items/:id/play", items::play);
    r.post("/api/items/:id/play/:episodeId", items::play_episode);
    r.patch("/api/items/:id/tracks", items::update_tracks);
    r.post("/api/items/:id/scan", items::scan_one);
    r.get("/api/items/:id/replacements", items::replacements);
    r.post("/api/items/:id/replacement", items::replace);
    r.get("/api/items/:id/metadata-object", items::metadata_object);
    r.post("/api/items/:id/chapters", items::update_chapters);
    r.get("/api/items/:id/ffprobe/:fileid", items::ffprobe);
    r.get("/api/items/:id/file/:fileid", items::get_file);
    r.delete("/api/items/:id/file/:fileid", items::delete_file);
    r.get("/api/items/:id/file/:fileid/download", items::download_file);
    r.get("/api/items/:id/ebook/:fileid?", items::get_ebook);
    r.patch("/api/items/:id/ebook/:fileid/status", items::ebook_status);

    r.post("/api/users", accounts::create);
    r.get("/api/users", accounts::list);
    r.get("/api/users/online", accounts::online);
    r.get("/api/users/:id", accounts::one);
    r.patch("/api/users/:id", accounts::update);
    r.delete("/api/users/:id", accounts::delete);
    r.patch("/api/users/:id/openid-unlink", accounts::unlink_openid);
    r.get("/api/users/:id/listening-sessions", accounts::user_listening_sessions);
    r.get("/api/users/:id/listening-stats", accounts::user_listening_stats);

    r.post("/api/collections", collections::create);
    r.get("/api/collections", collections::find_all);
    r.get("/api/collections/:id", collections::one);
    r.patch("/api/collections/:id", collections::update);
    r.delete("/api/collections/:id", collections::delete);
    r.post("/api/collections/:id/book", collections::add_book);
    r.delete("/api/collections/:id/book/:bookId", collections::remove_book);
    r.post("/api/collections/:id/batch/add", collections::add_batch);
    r.post("/api/collections/:id/batch/remove", collections::remove_batch);
    r.post("/api/playlists", collections::create_playlist);
    r.get("/api/playlists", collections::find_playlists);
    r.get("/api/playlists/:id", collections::one_playlist);
    r.patch("/api/playlists/:id", collections::update_playlist);
    r.delete("/api/playlists/:id", collections::delete_playlist);
    r.post("/api/playlists/:id/item", collections::add_item);
    r.delete("/api/playlists/:id/item/:libraryItemId/:episodeId?", collections::remove_item);
    r.post("/api/playlists/:id/batch/add", collections::add_items);
    r.post("/api/playlists/:id/batch/remove", collections::remove_items);
    r.post("/api/playlists/collection/:collectionId", collections::playlist_from_collection);

    r.get("/api/me", accounts::current);
    r.get("/api/me/sessions", accounts::sessions);
    r.delete("/api/me/sessions/:id", accounts::delete_session);
    r.get("/api/me/progress", accounts::all_progress);
    r.get("/api/me/bookmarks", accounts::bookmarks);
    r.get("/api/me/bookmarks/:libraryItemId", accounts::item_bookmarks);
    r.get("/api/me/listening-sessions", accounts::my_listening_sessions);
    r.get("/api/me/item/listening-sessions/:libraryItemId/:episodeId?", accounts::item_listening_sessions);
    r.get("/api/me/listening-stats", accounts::my_listening_stats);
    r.get("/api/me/progress/:id/remove-from-continue-listening", accounts::hide_item);
    r.get("/api/me/progress/:id/:episodeId?", accounts::get_progress);
    r.patch("/api/me/progress/batch/update", accounts::batch_update_progress);
    r.patch("/api/me/progress/:libraryItemId/:episodeId?", accounts::update_progress);
    r.delete("/api/me/progress/:id", accounts::remove_progress);
    r.post("/api/me/item/:id/bookmark", accounts::create_bookmark);
    r.patch("/api/me/item/:id/bookmark", accounts::update_bookmark);
    r.delete("/api/me/item/:id/bookmark/:time", accounts::remove_bookmark);
    r.patch("/api/me/password", accounts::change_password);
    r.get("/api/me/items-in-progress", accounts::items_in_progress);
    r.get("/api/me/series/:id/remove-from-continue-listening", accounts::hide_series_in_list);
    r.get("/api/me/series/:id/readd-to-continue-listening", accounts::show_series_in_list);
    r.get("/api/me/stats/year/:year", accounts::my_year);
    r.post("/api/me/ereader-devices", accounts::update_ereader_devices);

    r.get("/api/sessions", playback::list_all);
    r.get("/api/sessions/open", playback::list_open);
    r.delete("/api/sessions/:id", playback::delete);
    r.post("/api/sessions/batch/delete", playback::batch_delete);
    r.post("/api/session/local", playback::sync_one_local);
    r.post("/api/session/local-all", playback::sync_all_local);
    r.get("/api/session/:id", playback::get_open);
    r.post("/api/session/:id/sync", playback::sync_open);
    r.post("/api/session/:id/close", playback::close_open);

    r.open(get, "/api/authors/:id/image", covers::get_author_image);
    r.post("/api/share/mediaitem", share::create);
    r.delete("/api/share/mediaitem/:id", share::delete);
    r.get("/api/stats/year/:year", stats::admin_year);
    r.get("/api/stats/server", stats::server);
    r.post("/api/authorize", accounts::authorize);
    r
}
