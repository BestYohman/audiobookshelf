//! All addresses of the API.
use crate::db::db;
use crate::http::{code, json, ok, Req, Res, Routes};
use crate::json::J;
use crate::{accounts, auth, authors, backups, cfg, collections, covers, custom_providers, emails, feeds, find, info, items, libraries, misc, notifications, oidc, playback, podcasts, settings, share, stats, stream, tools, users, warn};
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
    r.open(get.clone(), "/auth/openid/mobile-redirect", oidc::mobile_redirect);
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

    r.open(get.clone(), "/feed/:slug", feeds::get);
    r.open(get.clone(), "/feed/:slug/item/:episodeId/*", feeds::episode);
    r.open(get.clone(), "/feed/:slug/:file", feeds::cover);
    r.get("/api/feeds", feeds::list);
    r.post("/api/feeds/item/:itemId/open", feeds::open_for_item);
    r.post("/api/feeds/collection/:collectionId/open", feeds::open_for_collection);
    r.post("/api/feeds/series/:seriesId/open", feeds::open_for_series);
    r.post("/api/feeds/:id/close", feeds::close_one);

    r.get("/api/backups", backups::list);
    r.post("/api/backups", backups::create);
    r.patch("/api/backups/path", backups::set_path);
    r.post("/api/backups/upload", backups::upload);
    r.delete("/api/backups/:id", backups::delete);
    r.get("/api/backups/:id/download", backups::download);
    r.get("/api/backups/:id/apply", backups::apply);

    r.get("/api/filesystem", misc::paths);
    r.post("/api/filesystem/pathexists", misc::path_exists_check);
    r.get("/api/authors/:id", authors::one);
    r.patch("/api/authors/:id", authors::update);
    r.delete("/api/authors/:id", authors::delete);
    r.post("/api/authors/:id/match", authors::quick_match);
    r.open(get, "/api/authors/:id/image", covers::get_author_image);
    r.post("/api/authors/:id/image", authors::upload_image);
    r.delete("/api/authors/:id/image", authors::delete_image);
    r.get("/api/series/:id", authors::one_series);
    r.patch("/api/series/:id", authors::update_series);

    r.get("/api/notifications", notifications::get);
    r.patch("/api/notifications", notifications::update);
    r.get("/api/notificationdata", notifications::data);
    r.get("/api/notifications/test", notifications::fire_test);
    r.post("/api/notifications", notifications::create);
    r.delete("/api/notifications/:id", notifications::remove);
    r.patch("/api/notifications/:id", notifications::update_one);
    r.get("/api/notifications/:id/test", notifications::test_one);
    r.get("/api/emails/settings", emails::get_settings);
    r.patch("/api/emails/settings", emails::patch_settings);
    r.post("/api/emails/test", emails::send_test);
    r.post("/api/emails/ereader-devices", emails::update_devices);
    r.post("/api/emails/send-ebook-to-device", emails::send_ebook);

    r.post("/api/podcasts", podcasts::create);
    r.post("/api/podcasts/feed", podcasts::feed);
    r.post("/api/podcasts/opml/parse", podcasts::parse_opml);
    r.post("/api/podcasts/opml/create", podcasts::create_from_opml);
    r.post("/api/podcasts/episodes/batch/get", podcasts::batch_get);
    r.post("/api/podcasts/episodes/batch/update", podcasts::batch_update);
    r.post("/api/podcasts/episodes/batch/delete", podcasts::batch_delete);
    r.post("/api/podcasts/episodes/batch/download", podcasts::batch_download);
    r.get("/api/podcasts/:id/checknew", podcasts::check_new);
    r.get("/api/podcasts/:id/downloads", podcasts::downloads);
    r.get("/api/podcasts/:id/clear-queue", podcasts::clear_queue);
    r.get("/api/podcasts/:id/search-episode", podcasts::find_episode);
    r.post("/api/podcasts/:id/download-episodes", podcasts::download_episodes);
    r.post("/api/podcasts/:id/match-episodes", podcasts::match_episodes);
    r.get("/api/podcasts/:id/episode/:episodeId", podcasts::episode);
    r.patch("/api/podcasts/:id/episode/:episodeId", podcasts::update_episode);
    r.delete("/api/podcasts/:id/episode/:episodeId", podcasts::remove_episode);

    r.get("/api/search/covers", find::covers_api);
    r.get("/api/search/books", find::books);
    r.get("/api/search/podcast", find::podcasts);
    r.get("/api/search/authors", find::author);
    r.get("/api/search/chapters", find::chapters);
    r.get("/api/search/providers", find::all_providers);

    r.post("/api/tools/item/:id/encode-m4b", tools::encode_m4b);
    r.delete("/api/tools/item/:id/encode-m4b", tools::cancel_m4b);
    r.post("/api/tools/item/:id/embed-metadata", tools::embed_metadata);
    r.post("/api/tools/batch/embed-metadata", tools::batch_embed);

    r.post("/api/cache/purge", misc::purge_cache);
    r.post("/api/cache/items/purge", misc::purge_items_cache);
    r.get("/api/custom-metadata-providers", custom_providers::list);
    r.post("/api/custom-metadata-providers", custom_providers::create);
    r.delete("/api/custom-metadata-providers/:id", custom_providers::delete);
    r.get("/api/api-keys", misc::keys);
    r.post("/api/api-keys", misc::create_key);
    r.patch("/api/api-keys/:id", misc::update_key);
    r.delete("/api/api-keys/:id", misc::delete_key);
    r.post("/api/upload", misc::upload);
    r.get("/api/tasks", misc::tasks);
    r.patch("/api/settings", misc::update_settings);
    r.patch("/api/sorting-prefixes", misc::update_sorting_prefixes);
    r.get("/api/tags", misc::tags);
    r.post("/api/tags/rename", misc::rename_tag);
    r.delete("/api/tags/:tag", misc::delete_tag);
    r.get("/api/genres", misc::genres);
    r.post("/api/genres/rename", misc::rename_genre);
    r.delete("/api/genres/:genre", misc::delete_genre);
    r.post("/api/validate-cron", misc::validate_cron);
    r.get("/api/auth-settings", misc::auth_settings);
    r.patch("/api/auth-settings", misc::update_auth_settings);
    r.post("/api/watcher/update", misc::watcher_update);
    r.get("/api/logger-data", misc::logger_data);
    r.post("/api/share/mediaitem", share::create);
    r.delete("/api/share/mediaitem/:id", share::delete);
    r.get("/api/stats/year/:year", stats::admin_year);
    r.get("/api/stats/server", stats::server);
    r.post("/api/authorize", accounts::authorize);
    r
}
