//! Worker thread implementation: compio runtime, CRIA `ApiClient`, command
//! handlers, streaming media downloads and cache maintenance.
//!
//! Everything in this file runs on the dedicated `ymp-online` thread. The
//! `ApiClient`/`cyper::Client` values are `!Send` and never leave that thread;
//! tasks spawned on the thread-local compio runtime share state through
//! `Rc<RefCell<ServiceState>>` (single-threaded).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use cria::{ApiClient, NcmError, PlaylistSnapshot, Query};
use futures::StreamExt;
use serde_json::Value;

use super::auth;
use super::cache::{self, CacheLayout, DownloadLayout, PartFile};
use super::parse;
use super::quality::{self, AudioLookup};
use super::types::*;
use super::{Command, CommandQueue, Event, OnlineRequest, Response};

const MAX_QR_SESSIONS: usize = 8;
const MAX_COVER_BYTES: u64 = 16 * 1024 * 1024;
const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(200);
const PROGRESS_MIN_BYTES: u64 = 512 * 1024;
const DOWNLOAD_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);

type StateRef = Rc<RefCell<ServiceState>>;

struct PendingQr {
    key: String,
    api: ApiClient,
    #[allow(dead_code)]
    created_at: Instant,
}

pub(super) struct ActiveOp {
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) generation: u64,
    pub(super) scoped: bool,
    pub(super) track_id: Option<i64>,
    pub(super) download_dir: Option<PathBuf>,
    pub(super) dedup_key: Option<String>,
}

struct ServiceState {
    paths: OnlinePaths,
    /// Live settings; `settings.enabled` is the single source of truth for
    /// enablement (there is no second boolean).
    settings: OnlineSettings,
    api: ApiClient,
    http: cyper::Client,
    device_id: String,
    auth: AuthState,
    saved_cookie: Option<String>,
    auth_stamp: Option<(SystemTime, u64)>,
    qr_sessions: Vec<PendingQr>,
    active: HashMap<u64, ActiveOp>,
}

impl ServiceState {
    fn auth_snapshot(&self) -> AuthSnapshot {
        AuthSnapshot {
            enabled: self.settings.enabled,
            state: self.auth.clone(),
        }
    }

    /// True when a login cookie is present (logged in or expired-but-stored).
    fn logged_in(&self) -> bool {
        self.saved_cookie
            .as_deref()
            .is_some_and(parse::cookie_has_login)
            || self.api
                .cookie()
                .as_deref()
                .is_some_and(parse::cookie_has_login)
            || matches!(self.auth, AuthState::LoggedIn(_))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.settings.effective_timeout_secs())
    }
}

#[derive(Clone)]
struct Emitter {
    tx: Sender<Event>,
    generation: Arc<AtomicU64>,
}

impl Emitter {
    fn respond(
        &self,
        request_id: u64,
        generation: u64,
        scoped: bool,
        result: Result<Response, ProviderError>,
    ) {
        if scoped && generation < self.generation.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.tx.send(Event::Response { request_id, result });
    }

    fn progress(&self, request_id: u64, generation: u64, progress: Progress) {
        if generation < self.generation.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.tx.send(Event::Progress { request_id, progress });
    }

    fn auth_changed(&self, auth: AuthSnapshot) {
        let _ = self.tx.send(Event::AuthChanged { auth });
    }
}

#[derive(Clone)]
struct CancelToken {
    flag: Arc<AtomicBool>,
    generation: u64,
    scoped: bool,
    shared_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
}

impl CancelToken {
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
            || self.shutdown.load(Ordering::SeqCst)
            || (self.scoped && self.generation < self.shared_generation.load(Ordering::SeqCst))
    }

    fn check(&self) -> Result<(), ProviderError> {
        if self.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            Ok(())
        }
    }
}

struct ActiveGuard {
    state: StateRef,
    request_id: u64,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.state.borrow_mut().active.remove(&self.request_id);
    }
}

/// Register an in-flight operation synchronously, before its task is spawned.
///
/// `Cancel` is handled directly by the worker loop, so the active entry (and
/// its shared cancellation flag) must exist before the spawned task can even be
/// polled; the same early registration makes single-flight dedup see queued
/// duplicates. Returns `false` when another active op holds the same dedup key.
pub(super) fn reserve_active(
    active: &mut HashMap<u64, ActiveOp>,
    request_id: u64,
    op: ActiveOp,
) -> bool {
    if let Some(key) = &op.dedup_key {
        let duplicate = active
            .values()
            .any(|existing| existing.dedup_key.as_deref() == Some(key.as_str()));
        if duplicate {
            return false;
        }
    }
    active.insert(request_id, op);
    true
}

/// Signal cancellation for one active operation (no-op when unknown).
pub(super) fn cancel_active(active: &HashMap<u64, ActiveOp>, target_request_id: u64) {
    if let Some(op) = active.get(&target_request_id) {
        op.cancel.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Worker entry point
// ---------------------------------------------------------------------------

pub(crate) fn worker_main(
    paths: OnlinePaths,
    settings: OnlineSettings,
    queue: Arc<CommandQueue>,
    tx: Sender<Event>,
    generation: Arc<AtomicU64>,
) {
    let runtime = match compio::runtime::RuntimeBuilder::new().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            queue.close();
            let _ = tx.send(Event::Closed);
            return;
        }
    };
    runtime.block_on(async move {
        let shutdown = Arc::new(AtomicBool::new(false));
        let http = match cyper::Client::builder().build() {
            Ok(client) => client,
            Err(_) => {
                queue.close();
                let _ = tx.send(Event::Closed);
                return;
            }
        };
        let emitter = Emitter {
            tx: tx.clone(),
            generation,
        };

        // Load stored credentials eagerly (local file only, no network).
        let stamp = auth::auth_file_stamp(&paths.auth_path);
        let mut api = ApiClient::new(None, http.clone());
        let mut saved_cookie = None;
        let mut auth_state = AuthState::LoggedOut;
        if let Ok(Some(file)) = auth::load_auth(&paths.auth_path) {
            api.set_device_id(file.device_id.clone());
            api.set_cookie(&file.cookie);
            saved_cookie = Some(file.cookie);
            auth_state = AuthState::LoggedIn(file.account);
        }
        api.set_timeout(Duration::from_secs(settings.effective_timeout_secs()));
        let device_id = api.device_id().to_string();

        let state: StateRef = Rc::new(RefCell::new(ServiceState {
            paths,
            settings,
            api,
            http,
            device_id,
            auth: auth_state,
            saved_cookie,
            auth_stamp: stamp,
            qr_sessions: Vec::new(),
            active: HashMap::new(),
        }));

        // Startup cleanup pass (local only) when enabled.
        {
            let run_cleanup = {
                let s = state.borrow();
                s.settings.enabled && s.settings.clean_on_startup
            };
            if run_cleanup {
                let (paths, settings) = {
                    let s = state.borrow();
                    (s.paths.clone(), s.settings.clone())
                };
                let cache = CacheLayout::new(&paths.cache_dir);
                let _ = cache::cleanup_cache(&cache, &settings, &HashSet::new(), SystemTime::now());
            }
        }

        loop {
            let Some(request) = queue.recv().await else {
                break;
            };
            let OnlineRequest {
                request_id,
                generation: req_generation,
                command,
            } = request;

            reload_auth_if_changed(&state, &emitter);

            match command {
                Command::Shutdown => {
                    shutdown.store(true, Ordering::SeqCst);
                    {
                        let s = state.borrow();
                        for op in s.active.values() {
                            op.cancel.store(true, Ordering::SeqCst);
                        }
                    }
                    let _ = tx.send(Event::Response {
                        request_id,
                        result: Ok(Response::Ack),
                    });
                    break;
                }
                Command::SetGeneration { generation: new_generation } => {
                    let s = state.borrow();
                    for op in s.active.values() {
                        if op.scoped && op.generation < new_generation {
                            op.cancel.store(true, Ordering::SeqCst);
                        }
                    }
                }
                Command::SetEnabled { enabled: new_enabled } => {
                    let snapshot = {
                        let mut s = state.borrow_mut();
                        s.settings.enabled = new_enabled;
                        if !new_enabled {
                            for op in s.active.values() {
                                op.cancel.store(true, Ordering::SeqCst);
                            }
                            s.qr_sessions.clear();
                        }
                        s.auth_snapshot()
                    };
                    emitter.auth_changed(snapshot.clone());
                    emitter.respond(
                        request_id,
                        req_generation,
                        false,
                        Ok(Response::Auth(snapshot)),
                    );
                }
                Command::SetSettings { settings: new_settings } => {
                    {
                        let mut s = state.borrow_mut();
                        // `enabled` is owned by the worker: SetSettings updates
                        // every operational field and preserves the live
                        // enablement (see `apply_settings_update`).
                        apply_settings_update(&mut s.settings, new_settings);
                        let timeout = s.timeout();
                        s.api.set_timeout(timeout);
                    }
                    emitter.respond(request_id, req_generation, false, Ok(Response::Ack));
                }
                Command::AuthState => {
                    let snapshot = state.borrow().auth_snapshot();
                    emitter.respond(
                        request_id,
                        req_generation,
                        false,
                        Ok(Response::Auth(snapshot)),
                    );
                }
                Command::Cancel { target_request_id } => {
                    {
                        let s = state.borrow();
                        cancel_active(&s.active, target_request_id);
                    }
                    emitter.respond(request_id, req_generation, false, Ok(Response::Ack));
                }
                Command::LoginQrCancel { key } => {
                    let stop = {
                        let mut s = state.borrow_mut();
                        match key {
                            Some(key) => s.qr_sessions.retain(|pending| pending.key != key),
                            None => s.qr_sessions.clear(),
                        }
                        // A worker force-started for an explicit login while
                        // the provider is disabled has no further work once
                        // the last pending QR login is gone: stop it so an
                        // abandoned login does not leak a worker thread.
                        !s.settings.enabled && s.qr_sessions.is_empty()
                    };
                    let _ = tx.send(Event::Response {
                        request_id,
                        result: Ok(Response::Ack),
                    });
                    if stop {
                        break;
                    }
                }
                Command::Logout => {
                    let result = handle_logout(&state, &emitter).await;
                    emitter.respond(request_id, req_generation, false, result);
                }
                Command::CleanupCache { protected_tracks } => {
                    let result = handle_cleanup_cache(&state, &protected_tracks);
                    emitter.respond(request_id, req_generation, false, result);
                }
                Command::ClearCache { protected_tracks } => {
                    let result = handle_clear_cache(&state, &protected_tracks);
                    emitter.respond(request_id, req_generation, false, result);
                }
                Command::ClearDownloads { protected_dirs } => {
                    let result = handle_clear_downloads(&state, &protected_dirs);
                    emitter.respond(request_id, req_generation, false, result);
                }
                other => {
                    let scoped = other.is_scoped();
                    if scoped && req_generation < emitter.generation.load(Ordering::SeqCst) {
                        continue;
                    }
                    // Register synchronously in the command loop, before the
                    // task is spawned: a `Cancel` (or a duplicate dedup key)
                    // queued in the same batch must see this operation even
                    // though the spawned task has not been polled yet.
                    let cancel = Arc::new(AtomicBool::new(false));
                    let op = ActiveOp {
                        cancel: cancel.clone(),
                        generation: req_generation,
                        scoped,
                        track_id: other.track_id(),
                        download_dir: None,
                        dedup_key: other.dedup_key(),
                    };
                    let reserved = {
                        let mut s = state.borrow_mut();
                        reserve_active(&mut s.active, request_id, op)
                    };
                    if !reserved {
                        emitter.respond(
                            request_id,
                            req_generation,
                            scoped,
                            Err(ProviderError::Busy),
                        );
                        continue;
                    }
                    let state = state.clone();
                    let emitter = emitter.clone();
                    let shared_shutdown = shutdown.clone();
                    compio::runtime::spawn(async move {
                        // Removes the registration on completion (including
                        // early returns and cancellation).
                        let guard = ActiveGuard {
                            state: state.clone(),
                            request_id,
                        };
                        let token = CancelToken {
                            flag: cancel,
                            generation: req_generation,
                            scoped,
                            shared_generation: emitter.generation.clone(),
                            shutdown: shared_shutdown,
                        };
                        let mut result = if token.is_cancelled() {
                            // Cancelled (or generation-stale) before first poll.
                            Err(ProviderError::Cancelled)
                        } else {
                            run_command(
                                &state,
                                &emitter,
                                &token,
                                request_id,
                                req_generation,
                                other,
                            )
                            .await
                        };
                        if token.is_cancelled() && result.is_ok() {
                            result = Err(ProviderError::Cancelled);
                        }
                        drop(guard);
                        emitter.respond(request_id, req_generation, scoped, result);
                    })
                    .detach();
                }
            }
            persist_cookie_if_changed(&state);
        }

        shutdown.store(true, Ordering::SeqCst);
        {
            let s = state.borrow();
            for op in s.active.values() {
                op.cancel.store(true, Ordering::SeqCst);
            }
        }
        let _ = tx.send(Event::Closed);
    });
}

// ---------------------------------------------------------------------------
// Auth reload / persistence
// ---------------------------------------------------------------------------

fn reload_auth_if_changed(state: &StateRef, emitter: &Emitter) {
    let (path, prev_stamp) = {
        let s = state.borrow();
        (s.paths.auth_path.clone(), s.auth_stamp)
    };
    let stamp = auth::auth_file_stamp(&path);
    if stamp == prev_stamp {
        return;
    }
    match auth::load_auth(&path) {
        Ok(Some(file)) => {
            let snapshot = {
                let mut s = state.borrow_mut();
                s.auth_stamp = stamp;
                s.saved_cookie = Some(file.cookie.clone());
                s.api.set_cookie(&file.cookie);
                if !file.device_id.is_empty() {
                    s.device_id = file.device_id.clone();
                    s.api.set_device_id(file.device_id);
                }
                s.auth = AuthState::LoggedIn(file.account);
                s.auth_snapshot()
            };
            emitter.auth_changed(snapshot);
        }
        Ok(None) => {
            let changed = {
                let mut s = state.borrow_mut();
                s.auth_stamp = stamp;
                let had_cookie = s.saved_cookie.is_some() || s.api.cookie().is_some();
                s.saved_cookie = None;
                s.api.clear_cookie();
                let changed = had_cookie || !matches!(s.auth, AuthState::LoggedOut);
                s.auth = AuthState::LoggedOut;
                changed
            };
            if changed {
                let snapshot = state.borrow().auth_snapshot();
                emitter.auth_changed(snapshot);
            }
        }
        Err(_) => {
            state.borrow_mut().auth_stamp = stamp;
        }
    }
}

fn persist_cookie_if_changed(state: &StateRef) {
    let (cookie, logged_in) = {
        let s = state.borrow();
        (s.api.cookie(), matches!(s.auth, AuthState::LoggedIn(_)))
    };
    let Some(cookie) = cookie else {
        return;
    };
    if !logged_in || !parse::cookie_has_login(&cookie) {
        return;
    }
    let changed = {
        let s = state.borrow();
        s.saved_cookie.as_deref() != Some(cookie.as_str())
    };
    if !changed {
        return;
    }
    let (paths, file) = {
        let s = state.borrow();
        let account = match &s.auth {
            AuthState::LoggedIn(account) | AuthState::Expired(account) => account.clone(),
            AuthState::LoggedOut => AccountSummary::default(),
        };
        (
            s.paths.clone(),
            auth::AuthFile::new(cookie.clone(), s.device_id.clone(), account),
        )
    };
    if auth::save_auth(&paths.auth_path, &file).is_ok() {
        let mut s = state.borrow_mut();
        s.saved_cookie = Some(cookie);
        s.auth_stamp = auth::auth_file_stamp(&paths.auth_path);
    }
}

// ---------------------------------------------------------------------------
// Error / state helpers
// ---------------------------------------------------------------------------

/// Apply a `SetSettings` update to the worker's live settings.
///
/// # Enablement contract
/// `settings.enabled` is the single source of truth for the worker, but it is
/// changed only by `SetEnabled`, a successful login (`true`) and `Logout`
/// (`false`). `SetSettings` replaces every operational field and preserves the
/// live `enabled` value, so a stale snapshot can never turn online back
/// on/off after a login or logout.
pub(super) fn apply_settings_update(current: &mut OnlineSettings, incoming: OnlineSettings) {
    let enabled = current.enabled;
    *current = incoming;
    current.enabled = enabled;
}

/// Login success writes the single enablement source of truth.
pub(super) fn mark_logged_in(settings: &mut OnlineSettings) {
    settings.enabled = true;
}

/// Logout writes the single enablement source of truth.
pub(super) fn mark_logged_out(settings: &mut OnlineSettings) {
    settings.enabled = false;
}

fn ensure_enabled(state: &StateRef) -> Result<(), ProviderError> {
    if state.borrow().settings.enabled {
        Ok(())
    } else {
        Err(ProviderError::NotEnabled)
    }
}

fn fresh_api(state: &ServiceState) -> ApiClient {
    let mut api = ApiClient::new(None, state.http.clone());
    api.set_device_id(state.device_id.clone());
    api.set_timeout(state.timeout());
    api
}

fn note_auth_failure(state: &StateRef, emitter: &Emitter) -> ProviderError {
    let had_login = state.borrow().logged_in();
    if !had_login {
        return ProviderError::NotAuthenticated;
    }
    let snapshot = {
        let mut s = state.borrow_mut();
        let prev = match &s.auth {
            AuthState::LoggedIn(account) | AuthState::Expired(account) => Some(account.clone()),
            AuthState::LoggedOut => None,
        };
        s.auth = match prev {
            Some(account) => AuthState::Expired(account),
            None => AuthState::LoggedOut,
        };
        s.auth_snapshot()
    };
    emitter.auth_changed(snapshot);
    ProviderError::LoginExpired
}

fn finalize_error(state: &StateRef, emitter: &Emitter, err: ProviderError) -> ProviderError {
    match err {
        ProviderError::NotAuthenticated => note_auth_failure(state, emitter),
        other => other,
    }
}

fn classify_ncm_error(state: &StateRef, emitter: &Emitter, err: NcmError) -> ProviderError {
    finalize_error(state, emitter, parse::map_ncm_error(err))
}

fn normalize_limit(limit: u32, default: u32, max: u32) -> u32 {
    if limit == 0 {
        default
    } else {
        limit.min(max).max(1)
    }
}

fn normalize_country_code(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        "86".to_string()
    } else {
        digits
    }
}

fn unavailable_error(
    state: &StateRef,
    track_id: i64,
    requested: Quality,
    reason: AudioUnavailableReason,
) -> ProviderError {
    let logged_in = state.borrow().logged_in();
    ProviderError::EmptyUrl {
        track_id,
        requested,
        reason: quality::refine_unavailable_reason(reason, logged_in),
    }
}

// ---------------------------------------------------------------------------
// Command dispatch for task-run commands
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn run_command(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    request_id: u64,
    generation: u64,
    command: Command,
) -> Result<Response, ProviderError> {
    match command {
        Command::RefreshAccount => handle_refresh_account(state, emitter, token).await,
        Command::LoginQrStart => handle_qr_start(state, token).await,
        Command::LoginQrPoll { key } => handle_qr_poll(state, emitter, token, key).await,
        Command::LoginQrCancel { key } => {
            let mut s = state.borrow_mut();
            match key {
                Some(key) => s.qr_sessions.retain(|pending| pending.key != key),
                None => s.qr_sessions.clear(),
            }
            Ok(Response::Ack)
        }
        Command::LoginEmail { email, password } => {
            handle_login_email(state, emitter, token, email, password).await
        }
        Command::LoginPhoneSendCode {
            phone,
            country_code,
        } => handle_phone_send_code(state, token, phone, country_code).await,
        Command::LoginPhoneSubmit {
            phone,
            captcha,
            country_code,
        } => handle_phone_submit(state, emitter, token, phone, captcha, country_code).await,
        Command::LoginCookie { cookie } => handle_login_cookie(state, emitter, token, cookie).await,
        Command::Search {
            query,
            kind,
            limit,
            offset,
        } => handle_search(state, emitter, token, query, kind, limit, offset).await,
        Command::UserPlaylists {
            uid,
            limit,
            offset,
        } => handle_user_playlists(state, emitter, token, uid, limit, offset).await,
        Command::PlaylistDetail { playlist_id } => {
            handle_playlist_detail(state, emitter, token, playlist_id).await
        }
        Command::PlaylistTracks {
            playlist_id,
            limit,
            offset,
        } => handle_playlist_tracks(state, emitter, token, playlist_id, limit, offset).await,
        Command::AlbumDetail { album_id } => {
            handle_album_detail(state, emitter, token, album_id).await
        }
        Command::ArtistDetail { artist_id } => {
            handle_artist_detail(state, emitter, token, artist_id).await
        }
        Command::ArtistSongs {
            artist_id,
            limit,
            offset,
            order,
        } => handle_artist_songs(state, emitter, token, artist_id, limit, offset, order).await,
        Command::ArtistAlbums {
            artist_id,
            limit,
            offset,
        } => handle_artist_albums(state, emitter, token, artist_id, limit, offset).await,
        Command::ResolveAudio {
            track_id,
            quality,
        } => {
            ensure_enabled(state)?;
            let source = resolve_play_source(state, emitter, token, track_id, quality).await?;
            Ok(Response::Audio(source))
        }
        Command::CacheAudio {
            track_id,
            quality,
            track,
        } => {
            handle_cache_audio(
                state, emitter, token, request_id, generation, track_id, quality, track,
            )
            .await
        }
        Command::DownloadAudio {
            track,
            quality,
            include_cover,
            include_lyrics,
        } => {
            handle_download_audio(
                state,
                emitter,
                token,
                request_id,
                generation,
                track,
                quality,
                include_cover,
                include_lyrics,
            )
            .await
        }
        Command::FetchLyrics { track_id, refresh } => {
            let payload = fetch_lyrics_payload(state, emitter, token, track_id, refresh).await?;
            Ok(Response::Lyrics(payload))
        }
        Command::FetchCover {
            track_id,
            url,
            refresh,
        } => handle_fetch_cover(state, emitter, token, track_id, url, refresh).await,
        Command::RecommendedPlaylists { limit } => {
            handle_recommended_playlists(state, emitter, token, limit).await
        }
        Command::DailySongs => handle_daily_songs(state, emitter, token).await,
        Command::PersonalFm => handle_personal_fm(state, emitter, token).await,
        Command::LikedSongs => handle_liked_songs(state, emitter, token).await,
        Command::SetSongLike { track_id, like } => {
            handle_set_song_like(state, emitter, token, track_id, like).await
        }
        Command::FetchPlaylistCover {
            playlist_id,
            url,
            refresh,
        } => {
            handle_fetch_playlist_cover(state, emitter, token, playlist_id, url, refresh).await
        }
        _ => Err(ProviderError::Internal {
            detail: "command is not handled by the task dispatcher".to_string(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Local maintenance handlers
// ---------------------------------------------------------------------------

fn active_track_ids(state: &StateRef) -> HashSet<i64> {
    let s = state.borrow();
    s.active.values().filter_map(|op| op.track_id).collect()
}

/// Merge in-flight operation track ids with the caller-provided protected set
/// (current/next playback, prefetched successor, pending resolutions).
fn merge_protected(
    active: impl IntoIterator<Item = i64>,
    extra: &HashSet<i64>,
) -> HashSet<i64> {
    let mut merged: HashSet<i64> = active.into_iter().collect();
    merged.extend(extra.iter().copied());
    merged
}

fn merged_protected_tracks(state: &StateRef, extra: &HashSet<i64>) -> HashSet<i64> {
    merge_protected(active_track_ids(state), extra)
}

#[cfg(test)]
pub(super) fn merge_protected_ids_for_test(
    active: &[i64],
    extra: &HashSet<i64>,
) -> HashSet<i64> {
    merge_protected(active.iter().copied(), extra)
}

fn handle_cleanup_cache(
    state: &StateRef,
    extra_protected: &HashSet<i64>,
) -> Result<Response, ProviderError> {
    let (paths, settings) = {
        let s = state.borrow();
        (s.paths.clone(), s.settings.clone())
    };
    let cache = CacheLayout::new(&paths.cache_dir);
    let protected = merged_protected_tracks(state, extra_protected);
    let report = cache::cleanup_cache(&cache, &settings, &protected, SystemTime::now())?;
    Ok(Response::CacheReport(report))
}

fn handle_clear_cache(
    state: &StateRef,
    extra_protected: &HashSet<i64>,
) -> Result<Response, ProviderError> {
    let paths = state.borrow().paths.clone();
    let cache = CacheLayout::new(&paths.cache_dir);
    let protected = merged_protected_tracks(state, extra_protected);
    let report = cache::clear_cache(&cache, &protected, SystemTime::now());
    Ok(Response::CacheReport(report))
}

fn handle_clear_downloads(
    state: &StateRef,
    extra_protected_dirs: &[PathBuf],
) -> Result<Response, ProviderError> {
    let (paths, mut protected_dirs) = {
        let s = state.borrow();
        let dirs: Vec<PathBuf> = s
            .active
            .values()
            .filter_map(|op| op.download_dir.clone())
            .collect();
        (s.paths.clone(), dirs)
    };
    protected_dirs.extend(extra_protected_dirs.iter().cloned());
    let root = paths.netease_download_root();
    let report = cache::clear_downloads(&root, &protected_dirs, SystemTime::now());
    Ok(Response::DownloadsCleared(report))
}

async fn handle_logout(state: &StateRef, emitter: &Emitter) -> Result<Response, ProviderError> {
    {
        let mut s = state.borrow_mut();
        for op in s.active.values() {
            op.cancel.store(true, Ordering::SeqCst);
        }
        s.qr_sessions.clear();
    }
    let (api, paths, had_session) = {
        let s = state.borrow();
        (s.api.clone(), s.paths.clone(), s.logged_in())
    };
    // Best-effort remote logout only when a session exists; bounded so a dead
    // network never stalls shutdown. Anonymous logout performs no network I/O.
    if had_session {
        let _ = compio::time::timeout(LOGOUT_TIMEOUT, api.logout(&Query::new())).await;
    }
    api.clear_cookie();
    let delete_result = auth::delete_auth(&paths.auth_path);
    let snapshot = {
        let mut s = state.borrow_mut();
        s.saved_cookie = None;
        s.auth = AuthState::LoggedOut;
        // Single source of truth: logout disables online.
        mark_logged_out(&mut s.settings);
        s.auth_stamp = auth::auth_file_stamp(&paths.auth_path);
        s.auth_snapshot()
    };
    emitter.auth_changed(snapshot.clone());
    delete_result?;
    Ok(Response::Auth(snapshot))
}

// ---------------------------------------------------------------------------
// Catalog handlers
// ---------------------------------------------------------------------------

async fn handle_search(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    query: String,
    kind: SearchKind,
    limit: u32,
    offset: u32,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err(ProviderError::InvalidInput {
            field: "query",
            detail: "search query must not be empty".to_string(),
        });
    }
    let limit = normalize_limit(limit, 30, 100);
    let api = state.borrow().api.clone();
    let q = Query::new()
        .param("keywords", &query)
        .param("type", kind.api_type())
        .param("limit", &limit.to_string())
        .param("offset", &offset.to_string());
    let resp = api
        .cloudsearch(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    let outcome = match kind {
        SearchKind::Song => {
            SearchOutcome::Songs(parse::parse_search_songs(&body, limit, offset))
        }
        SearchKind::Album => {
            SearchOutcome::Albums(parse::parse_search_albums(&body, limit, offset))
        }
        SearchKind::Artist => {
            SearchOutcome::Artists(parse::parse_search_artists(&body, limit, offset))
        }
        SearchKind::Playlist => {
            SearchOutcome::Playlists(parse::parse_search_playlists(&body, limit, offset))
        }
    };
    Ok(Response::Search(outcome))
}

async fn resolve_current_uid(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
) -> Result<i64, ProviderError> {
    if let Some(uid) = state.borrow().auth.account().and_then(|account| account.uid) {
        return Ok(uid);
    }
    {
        let s = state.borrow();
        if !s.logged_in() {
            return Err(ProviderError::NotAuthenticated);
        }
    }
    let api = state.borrow().api.clone();
    let resp = api
        .user_account(&Query::new())
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    if resp.business_code() != Some(200) {
        return Err(ProviderError::NotAuthenticated);
    }
    let account = parse::extract_account(&resp.body).ok_or(ProviderError::NotAuthenticated)?;
    let uid = account.uid.ok_or(ProviderError::NotAuthenticated)?;
    {
        let mut s = state.borrow_mut();
        let mut promote = false;
        match &mut s.auth {
            AuthState::LoggedIn(existing) | AuthState::Expired(existing) => {
                existing.merge_from(account.clone());
            }
            AuthState::LoggedOut => promote = true,
        }
        if promote {
            s.auth = AuthState::LoggedIn(account);
        }
    }
    Ok(uid)
}

async fn handle_user_playlists(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    uid: Option<i64>,
    limit: u32,
    offset: u32,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    let limit = normalize_limit(limit, 30, 100);
    let uid = match uid {
        Some(id) if id > 0 => id,
        Some(_) => {
            return Err(ProviderError::InvalidInput {
                field: "uid",
                detail: "uid must be positive".to_string(),
            })
        }
        None => resolve_current_uid(state, emitter, token).await?,
    };
    let api = state.borrow().api.clone();
    let q = Query::new()
        .param("uid", &uid.to_string())
        .param("limit", &limit.to_string())
        .param("offset", &offset.to_string());
    let resp = api
        .user_playlist(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    Ok(Response::UserPlaylists(parse::parse_user_playlists(
        &body, limit, offset,
    )))
}

async fn handle_playlist_detail(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    playlist_id: i64,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if playlist_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "playlist_id",
            detail: "playlist id must be positive".to_string(),
        });
    }
    let api = state.borrow().api.clone();
    let q = Query::new().param("id", &playlist_id.to_string());
    let resp = api
        .playlist_detail(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    let detail = parse::parse_playlist_detail(&body);
    if detail.playlist.id <= 0 {
        return Err(ProviderError::NotFound {
            what: "playlist",
        });
    }
    Ok(Response::PlaylistDetail(detail))
}

async fn handle_playlist_tracks(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    playlist_id: i64,
    limit: u32,
    offset: u32,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if playlist_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "playlist_id",
            detail: "playlist id must be positive".to_string(),
        });
    }
    let limit = normalize_limit(limit, 100, 500);
    let api = state.borrow().api.clone();
    let detail = api
        .playlist_detail(&Query::new().param("id", &playlist_id.to_string()))
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let snapshot = PlaylistSnapshot::from_detail(&detail)
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let page = api
        .playlist_tracks_page(&snapshot, offset as usize, limit as usize, &Query::new())
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(page).map_err(|err| finalize_error(state, emitter, err))?;
    let items = parse::parse_songs_list(&body);
    let total = snapshot.len() as u64;
    let has_more = (offset as u64).saturating_add(items.len() as u64) < total;
    Ok(Response::PlaylistTracks(Page {
        items,
        total: Some(total),
        limit,
        offset,
        has_more,
    }))
}

async fn handle_album_detail(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    album_id: i64,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if album_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "album_id",
            detail: "album id must be positive".to_string(),
        });
    }
    let api = state.borrow().api.clone();
    let resp = api
        .album(&Query::new().param("id", &album_id.to_string()))
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    let album = parse::parse_album(&body);
    if album.id <= 0 {
        return Err(ProviderError::NotFound { what: "album" });
    }
    Ok(Response::Album(album))
}

async fn handle_artist_detail(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    artist_id: i64,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if artist_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "artist_id",
            detail: "artist id must be positive".to_string(),
        });
    }
    let api = state.borrow().api.clone();
    let resp = api
        .artists(&Query::new().param("id", &artist_id.to_string()))
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    let detail = parse::parse_artist_detail(&body);
    if detail.artist.id <= 0 && detail.artist.name.is_empty() {
        return Err(ProviderError::NotFound { what: "artist" });
    }
    Ok(Response::Artist(detail))
}

async fn handle_artist_songs(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    artist_id: i64,
    limit: u32,
    offset: u32,
    order: ArtistSongOrder,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if artist_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "artist_id",
            detail: "artist id must be positive".to_string(),
        });
    }
    let limit = normalize_limit(limit, 100, 200);
    let api = state.borrow().api.clone();
    let q = Query::new()
        .param("id", &artist_id.to_string())
        .param("order", order.as_str())
        .param("limit", &limit.to_string())
        .param("offset", &offset.to_string());
    let resp = api
        .artist_songs(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    Ok(Response::ArtistSongs(parse::parse_artist_songs(
        &body, limit, offset,
    )))
}

async fn handle_artist_albums(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    artist_id: i64,
    limit: u32,
    offset: u32,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if artist_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "artist_id",
            detail: "artist id must be positive".to_string(),
        });
    }
    let limit = normalize_limit(limit, 30, 100);
    let api = state.borrow().api.clone();
    let q = Query::new()
        .param("id", &artist_id.to_string())
        .param("limit", &limit.to_string())
        .param("offset", &offset.to_string());
    let resp = api
        .artist_album(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    Ok(Response::ArtistAlbums(parse::parse_artist_albums(
        &body, limit, offset,
    )))
}

// ---------------------------------------------------------------------------
// Audio URL resolution
// ---------------------------------------------------------------------------

async fn resolve_play_source(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    track_id: i64,
    requested: Quality,
) -> Result<AudioSource, ProviderError> {
    if track_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let api = state.borrow().api.clone();
    let id = track_id.to_string();
    let mut reason = AudioUnavailableReason::Unknown;
    let mut last_error: Option<ProviderError> = None;

    let q_v1 = Query::new()
        .param("id", &id)
        .param("level", requested.as_api_level());
    match api.song_url_v1(&q_v1).await {
        Ok(resp) => {
            token.check()?;
            match parse::check_success_body(resp) {
                Ok(body) => match quality::parse_audio_body(
                    &body,
                    track_id,
                    requested,
                    AudioEndpoint::PlayV1,
                ) {
                    Ok(AudioLookup::Ready(source)) => return Ok(source),
                    Ok(AudioLookup::Unavailable(found)) => {
                        reason = quality::choose_reason(reason, found);
                    }
                    Err(err) => {
                        // Unknown/unsupported/encrypted format (or other non-retryable
                        // protocol error) is rejected immediately.
                        return Err(finalize_error(state, emitter, err));
                    }
                },
                Err(err) => {
                    let err = finalize_error(state, emitter, err);
                    match err {
                        ProviderError::NotAuthenticated | ProviderError::LoginExpired => {
                            reason = quality::choose_reason(
                                reason,
                                AudioUnavailableReason::LoginRequired,
                            );
                        }
                        other if other.is_retryable() => return Err(other),
                        other => last_error = Some(other),
                    }
                }
            }
        }
        Err(err) => {
            let err = classify_ncm_error(state, emitter, err);
            match err {
                ProviderError::NotAuthenticated | ProviderError::LoginExpired => {
                    reason = quality::choose_reason(reason, AudioUnavailableReason::LoginRequired);
                }
                other if other.is_retryable() => return Err(other),
                other => last_error = Some(other),
            }
        }
    }

    token.check()?;
    // Legacy fallback for songs that only expose `/song/url`.
    let q_legacy = Query::new()
        .param("id", &id)
        .param("br", quality::legacy_br_for(requested));
    match api.song_url(&q_legacy).await {
        Ok(resp) => {
            token.check()?;
            let body = parse::check_success_body(resp)
                .map_err(|err| finalize_error(state, emitter, err))?;
            match quality::parse_audio_body(&body, track_id, requested, AudioEndpoint::Legacy)
                .map_err(|err| finalize_error(state, emitter, err))?
            {
                AudioLookup::Ready(source) => Ok(source),
                AudioLookup::Unavailable(found) => {
                    let merged = quality::choose_reason(reason, found);
                    Err(unavailable_error(state, track_id, requested, merged))
                }
            }
        }
        Err(err) => {
            let err = classify_ncm_error(state, emitter, err);
            if err.is_retryable() {
                return Err(err);
            }
            if reason != AudioUnavailableReason::Unknown {
                Err(unavailable_error(state, track_id, requested, reason))
            } else {
                Err(last_error.unwrap_or(err))
            }
        }
    }
}

enum DownloadStep {
    Ready(AudioSource),
    Unavailable(AudioUnavailableReason),
    Failed(ProviderError),
}

#[allow(clippy::too_many_arguments)]
async fn download_attempt(
    api: &ApiClient,
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    track_id: i64,
    requested: Quality,
    endpoint: AudioEndpoint,
) -> Result<DownloadStep, ProviderError> {
    let id = track_id.to_string();
    let result = match endpoint {
        AudioEndpoint::DownloadV1 => {
            let q = Query::new()
                .param("id", &id)
                .param("level", requested.as_api_level());
            api.song_download_url_v1(&q).await
        }
        AudioEndpoint::PlayV1 => {
            let q = Query::new()
                .param("id", &id)
                .param("level", requested.as_api_level());
            api.song_url_v1(&q).await
        }
        AudioEndpoint::Legacy => {
            let q = Query::new()
                .param("id", &id)
                .param("br", quality::legacy_br_for(requested));
            api.song_url(&q).await
        }
    };
    token.check()?;
    let classify = |err: ProviderError| -> Result<DownloadStep, ProviderError> {
        match finalize_error(state, emitter, err) {
            ProviderError::NotAuthenticated | ProviderError::LoginExpired => {
                Ok(DownloadStep::Unavailable(AudioUnavailableReason::LoginRequired))
            }
            other if other.is_retryable() => Err(other),
            other => Ok(DownloadStep::Failed(other)),
        }
    };
    let resp = match result {
        Ok(resp) => resp,
        Err(err) => return classify(parse::map_ncm_error(err)),
    };
    let body = match parse::check_success_body(resp) {
        Ok(body) => body,
        Err(err) => return classify(err),
    };
    match quality::parse_audio_body(&body, track_id, requested, endpoint) {
        Ok(AudioLookup::Ready(source)) => Ok(DownloadStep::Ready(source)),
        Ok(AudioLookup::Unavailable(reason)) => Ok(DownloadStep::Unavailable(reason)),
        Err(err) => classify(err),
    }
}

/// Download URL chain: `song_download_url_v1` → `song_url_v1` → legacy `song_url`.
/// Preview/trial streams are never accepted for downloads.
async fn resolve_download_source(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    track_id: i64,
    requested: Quality,
) -> Result<AudioSource, ProviderError> {
    if track_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let api = state.borrow().api.clone();
    let mut reason = AudioUnavailableReason::Unknown;
    let mut last_error: Option<ProviderError> = None;
    for endpoint in [
        AudioEndpoint::DownloadV1,
        AudioEndpoint::PlayV1,
        AudioEndpoint::Legacy,
    ] {
        token.check()?;
        match download_attempt(&api, state, emitter, token, track_id, requested, endpoint).await? {
            DownloadStep::Ready(source) => {
                if source.trial {
                    reason = quality::choose_reason(reason, AudioUnavailableReason::VipRequired);
                    continue;
                }
                return Ok(source);
            }
            DownloadStep::Unavailable(found) => {
                reason = quality::choose_reason(reason, found);
            }
            DownloadStep::Failed(err) => {
                last_error = Some(err);
            }
        }
    }
    if reason != AudioUnavailableReason::Unknown {
        Err(unavailable_error(state, track_id, requested, reason))
    } else if let Some(err) = last_error {
        Err(err)
    } else {
        Err(unavailable_error(
            state,
            track_id,
            requested,
            AudioUnavailableReason::Unknown,
        ))
    }
}

// ---------------------------------------------------------------------------
// Media transfer helpers
// ---------------------------------------------------------------------------

enum FetchEvent {
    Headers(Option<u64>),
    Chunk(u64, Option<u64>),
}

pub(super) struct FetchedMedia {
    pub(super) part: PartFile,
    pub(super) written: u64,
    pub(super) content_length: Option<u64>,
}

/// Validate a completed media transfer and atomically move it into place.
///
/// The integrity boundary is the actual received byte count and, when the
/// server sent one, `Content-Length`. The API-reported `size` (`api_size`) is
/// advisory only: stale metadata must not fail an otherwise complete, valid
/// audio file. Empty bodies and non-audio payloads are rejected earlier by
/// `validate_audio_head` and `PartFile::finish`.
pub(super) fn finish_fetched_media(
    fetched: FetchedMedia,
    final_path: &Path,
    api_size: u64,
) -> Result<u64, ProviderError> {
    let _ = api_size; // advisory hint only; Content-Length + actual bytes rule
    let FetchedMedia {
        part,
        written,
        content_length,
    } = fetched;
    let expected = match content_length {
        Some(total) if total != written => {
            return Err(ProviderError::Storage {
                detail: format!(
                    "media response size did not match Content-Length (expected {total} bytes, got {written})"
                ),
            });
        }
        Some(total) => Some(total),
        None => None,
    };
    part.finish(final_path, expected)
}

/// Whether a URL belongs to NetEase infrastructure (only those hosts receive
/// the session cookie when fetching media; arbitrary hosts never do).
pub fn is_netease_host(url: &str) -> bool {
    let Some(scheme_end) = url.find("://") else {
        return false;
    };
    let rest = &url[scheme_end + 3..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    host == "126.net"
        || host.ends_with(".126.net")
        || host == "163.com"
        || host.ends_with(".163.com")
        || host == "netease.com"
        || host.ends_with(".netease.com")
}

/// Attach the session cookie only to HTTPS URLs on NetEase hosts.
///
/// Plain-HTTP URLs never receive the cookie even when the host matches (the
/// session must not leak in transit), arbitrary hosts never do, and an
/// anonymous-only cookie (`MUSIC_A`) is not a session and is never attached.
pub(super) fn media_cookie_for_url(url: &str, cookie: Option<String>) -> Option<String> {
    if url.starts_with("https://") && is_netease_host(url) {
        cookie.filter(|value| parse::cookie_has_login(value))
    } else {
        None
    }
}

fn http_status_error(status: u16) -> ProviderError {
    match status {
        401 | 403 | 404 | 410 => ProviderError::CopyrightRestricted,
        429 => ProviderError::RateLimited {
            retry_after_ms: None,
        },
        500..=599 => ProviderError::Offline,
        code => ProviderError::ProtocolError {
            code: Some(code as i64),
            detail: "media server rejected the request".to_string(),
        },
    }
}

/// Stream a media URL into a `.part` file with progress, idle timeout,
/// cancellation checks and optional size cap. The returned [`PartFile`] still
/// needs [`PartFile::finish`]; dropping it removes the temp file.
#[allow(clippy::too_many_arguments)]
async fn fetch_media_to_part(
    http: &cyper::Client,
    url: &str,
    cookie: Option<&str>,
    tmp_dir: &Path,
    token: &CancelToken,
    phase_timeout: Duration,
    max_bytes: Option<u64>,
    mut on_event: impl FnMut(FetchEvent),
) -> Result<FetchedMedia, ProviderError> {
    quality::validate_stream_url(url)?;
    let mut request = http.get(url).map_err(|_| ProviderError::ProtocolError {
        code: None,
        detail: "could not build media request".to_string(),
    })?;
    request = request
        .header("Accept-Encoding", "identity")
        .map_err(|_| ProviderError::Internal {
            detail: "could not prepare media request".to_string(),
        })?
        .header("Referer", "https://music.163.com/")
        .map_err(|_| ProviderError::Internal {
            detail: "could not prepare media request".to_string(),
        })?
        .header("User-Agent", DOWNLOAD_UA)
        .map_err(|_| ProviderError::Internal {
            detail: "could not prepare media request".to_string(),
        })?;
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie).map_err(|_| ProviderError::Internal {
            detail: "could not attach media session".to_string(),
        })?;
    }
    let response = compio::time::timeout(phase_timeout, request.send())
        .await
        .map_err(|_| ProviderError::Timeout)?
        .map_err(|_| ProviderError::Offline)?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(http_status_error(status));
    }
    if let Some(content_type) = response.headers().get("content-type").and_then(|v| v.to_str().ok()) {
        let content_type = content_type.to_ascii_lowercase();
        if content_type.starts_with("text/")
            || content_type.contains("json")
            || content_type.contains("xml")
            || content_type.contains("html")
        {
            return Err(ProviderError::ProtocolError {
                code: None,
                detail: "unexpected media content type".to_string(),
            });
        }
    }
    let content_length = response.content_length();
    if let (Some(limit), Some(length)) = (max_bytes, content_length) {
        if length > limit {
            return Err(ProviderError::ProtocolError {
                code: None,
                detail: "media response is too large".to_string(),
            });
        }
    }
    on_event(FetchEvent::Headers(content_length));
    let mut stream = Box::pin(response.bytes_stream());
    let mut part = PartFile::create_in(tmp_dir)?;
    let mut written = 0u64;
    // Leading bytes used to sniff the real container: an error page served
    // with an audio content type (or a non-audio body) is rejected instead of
    // being stored as a valid file.
    let mut head: Vec<u8> = Vec::new();
    loop {
        token.check()?;
        let next = compio::time::timeout(phase_timeout, stream.next())
            .await
            .map_err(|_| ProviderError::Timeout)?;
        match next {
            Some(Ok(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                if head.len() < quality::MAGIC_SNIFF_BYTES {
                    let take = (quality::MAGIC_SNIFF_BYTES - head.len()).min(chunk.len());
                    head.extend_from_slice(&chunk[..take]);
                    if head.len() >= 12 {
                        quality::validate_audio_head(&head)?;
                    }
                }
                written = written.saturating_add(chunk.len() as u64);
                if let Some(limit) = max_bytes {
                    if written > limit {
                        return Err(ProviderError::ProtocolError {
                            code: None,
                            detail: "media response is too large".to_string(),
                        });
                    }
                }
                if let Some(total) = content_length {
                    if written > total {
                        return Err(ProviderError::Storage {
                            detail: "media response exceeded its declared size".to_string(),
                        });
                    }
                }
                part.write_all(&chunk)?;
                on_event(FetchEvent::Chunk(written, content_length));
            }
            Some(Err(_)) => return Err(ProviderError::Offline),
            None => break,
        }
    }
    token.check()?;
    // Re-check the completed head (also covers bodies shorter than 12 bytes).
    quality::validate_audio_head(&head)?;
    if let Some(total) = content_length {
        if written != total {
            return Err(ProviderError::Storage {
                detail: format!(
                    "media response size did not match Content-Length (expected {total} bytes, got {written})"
                ),
            });
        }
    }
    Ok(FetchedMedia {
        part,
        written,
        content_length,
    })
}

/// Small binary resource (cover) fetched fully into memory with its
/// `Content-Type` header (used only as an extension-inference hint).
struct FetchedSmall {
    bytes: Vec<u8>,
    content_type: Option<String>,
}

/// Fetch a small binary resource (cover) fully into memory with a size cap.
async fn fetch_small_bytes(
    http: &cyper::Client,
    url: &str,
    cookie: Option<&str>,
    phase_timeout: Duration,
    max_bytes: u64,
) -> Result<FetchedSmall, ProviderError> {
    quality::validate_stream_url(url)?;
    let mut request = http.get(url).map_err(|_| ProviderError::ProtocolError {
        code: None,
        detail: "could not build media request".to_string(),
    })?;
    request = request
        .header("Accept-Encoding", "identity")
        .map_err(|_| ProviderError::Internal {
            detail: "could not prepare media request".to_string(),
        })?
        .header("Referer", "https://music.163.com/")
        .map_err(|_| ProviderError::Internal {
            detail: "could not prepare media request".to_string(),
        })?
        .header("User-Agent", DOWNLOAD_UA)
        .map_err(|_| ProviderError::Internal {
            detail: "could not prepare media request".to_string(),
        })?;
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie).map_err(|_| ProviderError::Internal {
            detail: "could not attach media session".to_string(),
        })?;
    }
    let response = compio::time::timeout(phase_timeout, request.send())
        .await
        .map_err(|_| ProviderError::Timeout)?
        .map_err(|_| ProviderError::Offline)?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(http_status_error(status));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(length) = response.content_length() {
        if length > max_bytes {
            return Err(ProviderError::ProtocolError {
                code: None,
                detail: "media response is too large".to_string(),
            });
        }
    }
    let mut stream = Box::pin(response.bytes_stream());
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let next = compio::time::timeout(phase_timeout, stream.next())
            .await
            .map_err(|_| ProviderError::Timeout)?;
        match next {
            Some(Ok(chunk)) => {
                if bytes.len().saturating_add(chunk.len()) as u64 > max_bytes {
                    return Err(ProviderError::ProtocolError {
                        code: None,
                        detail: "media response is too large".to_string(),
                    });
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(_)) => return Err(ProviderError::Offline),
            None => break,
        }
    }
    if bytes.is_empty() {
        return Err(ProviderError::ProtocolError {
            code: None,
            detail: "media response was empty".to_string(),
        });
    }
    Ok(FetchedSmall {
        bytes,
        content_type,
    })
}

struct ProgressReporter<'a> {
    emitter: &'a Emitter,
    request_id: u64,
    generation: u64,
    track_id: i64,
    kind: TransferKind,
    last_emit: Instant,
    last_bytes: u64,
}

impl<'a> ProgressReporter<'a> {
    fn new(
        emitter: &'a Emitter,
        request_id: u64,
        generation: u64,
        track_id: i64,
        kind: TransferKind,
    ) -> Self {
        let mut reporter = Self {
            emitter,
            request_id,
            generation,
            track_id,
            kind,
            last_emit: Instant::now() - Duration::from_secs(1),
            last_bytes: 0,
        };
        reporter.force(TransferStage::Resolving, 0, None);
        reporter
    }

    fn emit(&self, stage: TransferStage, bytes_done: u64, bytes_total: Option<u64>) {
        self.emitter.progress(
            self.request_id,
            self.generation,
            Progress {
                track_id: self.track_id,
                kind: self.kind,
                stage,
                bytes_done,
                bytes_total,
            },
        );
    }

    fn force(&mut self, stage: TransferStage, bytes_done: u64, bytes_total: Option<u64>) {
        self.emit(stage, bytes_done, bytes_total);
        self.last_emit = Instant::now();
        self.last_bytes = bytes_done;
    }

    fn chunk(&mut self, bytes_done: u64, bytes_total: Option<u64>) {
        let now = Instant::now();
        let finished = bytes_total.is_some_and(|total| bytes_done >= total);
        if finished
            || now.duration_since(self.last_emit) >= PROGRESS_MIN_INTERVAL
            || bytes_done.saturating_sub(self.last_bytes) >= PROGRESS_MIN_BYTES
        {
            self.emit(TransferStage::Downloading, bytes_done, bytes_total);
            self.last_emit = now;
            self.last_bytes = bytes_done;
        }
    }
}

// ---------------------------------------------------------------------------
// Audio caching / downloads
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn handle_cache_audio(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    request_id: u64,
    generation: u64,
    track_id: i64,
    quality: Quality,
    track: Option<OnlineTrack>,
) -> Result<Response, ProviderError> {
    if track_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let (paths, settings) = {
        let s = state.borrow();
        (s.paths.clone(), s.settings.clone())
    };
    let cache = CacheLayout::new(&paths.cache_dir);
    // Cache hit: zero network requests, served even while online is disabled
    // (local-first / offline playback of already cached audio).
    if let Some(hit) = cache::lookup_audio(&cache, track_id, quality) {
        return Ok(Response::CachedAudio(hit));
    }
    ensure_enabled(state)?;
    let mut reporter = ProgressReporter::new(
        emitter,
        request_id,
        generation,
        track_id,
        TransferKind::CacheAudio,
    );
    token.check()?;
    let source = resolve_play_source(state, emitter, token, track_id, quality).await?;
    token.check()?;

    let final_path = cache.audio_path(track_id, quality, &source.file_type);
    let tmp_dir = cache.tmp_dir();
    let (http, cookie) = {
        let s = state.borrow();
        (s.http.clone(), s.api.cookie())
    };
    let cookie = media_cookie_for_url(&source.url, cookie);
    let phase_timeout = Duration::from_secs(settings.effective_timeout_secs());
    let expected_hint = if source.size > 0 { Some(source.size) } else { None };
    let fetched = fetch_media_to_part(
        &http,
        &source.url,
        cookie.as_deref(),
        &tmp_dir,
        token,
        phase_timeout,
        None,
        |event| match event {
            FetchEvent::Headers(length) => {
                reporter.force(TransferStage::Downloading, 0, length.or(expected_hint));
            }
            FetchEvent::Chunk(done, total) => reporter.chunk(done, total.or(expected_hint)),
        },
    )
    .await?;
    let expected = fetched.content_length.or(expected_hint);
    reporter.force(TransferStage::Finalizing, fetched.written, expected);
    let written = finish_fetched_media(fetched, &final_path, source.size)?;
    let mut meta = cache::build_audio_meta(track_id, &source, track);
    meta.size = written;
    cache::write_audio_meta(&cache, &meta)?;
    let cached = CachedAudio {
        track_id,
        requested: quality,
        level: source.level.clone(),
        actual_quality: source.actual_quality,
        file_type: source.file_type.clone(),
        path: final_path,
        size: written,
        br: source.br,
        cache_hit: false,
        downgraded: source.downgraded,
        trial: source.trial,
    };
    reporter.force(TransferStage::Done, written, Some(written));
    Ok(Response::CachedAudio(cached))
}

async fn fetch_lyrics_payload(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    track_id: i64,
    refresh: bool,
) -> Result<LyricPayload, ProviderError> {
    if track_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let paths = state.borrow().paths.clone();
    let cache = CacheLayout::new(&paths.cache_dir);
    if !refresh {
        // Non-empty cached lyrics are served even while online is disabled.
        if let Some(payload) = cache::load_cached_lyrics(&cache, track_id) {
            return Ok(payload);
        }
    }
    ensure_enabled(state)?;
    let api = state.borrow().api.clone();
    let resp = api
        .lyric_new(&Query::new().param("id", &track_id.to_string()))
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    let payload = parse::parse_lyric_payload(&body);
    // Lyrics caching is best effort: a read-only cache must not block display.
    // All-empty payloads are never cached (and stale empties are removed).
    let _ = store_lyrics_cache_if_nonempty(&cache, track_id, &payload);
    Ok(payload)
}

/// Cache a lyric payload unless every lyric field is empty.
///
/// An all-empty payload is treated as a transient miss: it is never cached and
/// any stale empty cache entry is removed, so a later `refresh: false` request
/// retries the network instead of permanently serving "no lyrics".
pub(super) fn store_lyrics_cache_if_nonempty(
    cache: &CacheLayout,
    track_id: i64,
    payload: &LyricPayload,
) -> Result<bool, ProviderError> {
    if payload.is_empty() {
        match std::fs::remove_file(cache.lyric_path(track_id)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ProviderError::Storage {
                    detail: format!("could not remove empty lyric cache ({})", err.kind()),
                })
            }
        }
        return Ok(false);
    }
    cache::write_cached_lyrics(cache, track_id, payload)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn handle_download_audio(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    request_id: u64,
    generation: u64,
    track: OnlineTrack,
    quality: Quality,
    include_cover: bool,
    include_lyrics: bool,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if track.id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let (paths, settings) = {
        let s = state.borrow();
        (s.paths.clone(), s.settings.clone())
    };
    if settings.download_transcode != DownloadTranscode::Original {
        // AAC encoding is a reserved placeholder: no encoder is bundled.
        return Err(ProviderError::NotImplemented {
            feature: "AAC transcoding",
        });
    }
    let track_id = track.id;
    let mut reporter = ProgressReporter::new(
        emitter,
        request_id,
        generation,
        track_id,
        TransferKind::DownloadAudio,
    );
    token.check()?;
    let mut source = resolve_download_source(state, emitter, token, track_id, quality).await?;
    if source.trial {
        // Preview clips are not downloadable content.
        return Err(ProviderError::VipRequired);
    }
    token.check()?;

    let layout = DownloadLayout::new(&paths.download_dir);
    let artist = track.artist_display();
    let album = track.album_display();
    let dest = layout.track_path(
        &artist,
        &album,
        track.disc_no,
        track.track_no,
        &track.title,
        &source.file_type,
    );
    let dest_dir = dest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| layout.root().to_path_buf());
    {
        let mut s = state.borrow_mut();
        if let Some(op) = s.active.get_mut(&request_id) {
            op.download_dir = Some(dest_dir.clone());
        }
    }

    let tmp_dir = layout.tmp_dir();
    let (http, cookie) = {
        let s = state.borrow();
        (s.http.clone(), s.api.cookie())
    };
    let cookie = media_cookie_for_url(&source.url, cookie);
    let phase_timeout = Duration::from_secs(settings.effective_timeout_secs());
    let expected_hint = if source.size > 0 { Some(source.size) } else { None };
    let fetched = fetch_media_to_part(
        &http,
        &source.url,
        cookie.as_deref(),
        &tmp_dir,
        token,
        phase_timeout,
        None,
        |event| match event {
            FetchEvent::Headers(length) => {
                reporter.force(TransferStage::Downloading, 0, length.or(expected_hint));
            }
            FetchEvent::Chunk(done, total) => reporter.chunk(done, total.or(expected_hint)),
        },
    )
    .await?;
    token.check()?;
    let expected = fetched.content_length.or(expected_hint);
    reporter.force(TransferStage::Finalizing, fetched.written, expected);
    let written = finish_fetched_media(fetched, &dest, source.size)?;
    // Drop the signed URL from memory early; it was never persisted.
    source.url.clear();

    // Sidecars are best effort and never fail the audio download.
    let mut cover_path = None;
    if include_cover {
        if let Some(cover_url) = track
            .cover_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            let cookie = {
                let s = state.borrow();
                media_cookie_for_url(cover_url, s.api.cookie())
            };
            if let Ok(fetched) = fetch_small_bytes(
                &http,
                cover_url,
                cookie.as_deref(),
                phase_timeout,
                MAX_COVER_BYTES,
            )
            .await
            {
                let bytes = fetched.bytes;
                if let Some(ext) = cache::sniff_image_ext(&bytes) {
                    let sidecar = DownloadLayout::cover_sidecar_path(&dest_dir, ext);
                    if cache::write_atomic(&sidecar, &bytes, Some(bytes.len() as u64)).is_ok() {
                        cover_path = Some(sidecar);
                    }
                }
            }
        }
    }
    let mut lyric_path = None;
    if include_lyrics {
        if let Ok(payload) = fetch_lyrics_payload(state, emitter, token, track_id, true).await {
            if let Some(text) = payload.sidecar_text() {
                let sidecar = DownloadLayout::lyric_sidecar_path(&dest);
                if cache::write_atomic(&sidecar, text.as_bytes(), None).is_ok() {
                    lyric_path = Some(sidecar);
                }
            }
        }
    }
    token.check()?;
    let result = DownloadResult {
        track_id,
        path: dest,
        file_type: source.file_type.clone(),
        requested: quality,
        level: source.level.clone(),
        actual_quality: source.actual_quality,
        br: source.br,
        size: written,
        downgraded: source.downgraded,
        cover_path,
        lyric_path,
    };
    reporter.force(TransferStage::Done, written, Some(written));
    Ok(Response::Download(result))
}

async fn handle_fetch_cover(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    track_id: i64,
    url: Option<String>,
    refresh: bool,
) -> Result<Response, ProviderError> {
    if track_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let (paths, settings) = {
        let s = state.borrow();
        (s.paths.clone(), s.settings.clone())
    };
    let cache = CacheLayout::new(&paths.cache_dir);
    if !refresh {
        // Non-empty cached covers are served even while online is disabled.
        if let Some((path, file_type)) = cache.find_cover(track_id) {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.file_type().is_file() && meta.len() > 0 {
                    return Ok(Response::Cover(CoverResult {
                        track_id,
                        path,
                        file_type,
                        size: meta.len(),
                        cache_hit: true,
                    }));
                }
            }
        }
    }
    ensure_enabled(state)?;
    let mut cover_url = url
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if cover_url.is_none() {
        cover_url = cache::read_audio_meta(&cache, track_id)
            .and_then(|meta| meta.track)
            .and_then(|track| track.cover_url);
    }
    if cover_url.is_none() {
        let api = state.borrow().api.clone();
        let resp = api
            .song_detail(&Query::new().param("ids", &track_id.to_string()))
            .await
            .map_err(|err| classify_ncm_error(state, emitter, err))?;
        token.check()?;
        let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
        cover_url = parse::parse_songs_list(&body)
            .into_iter()
            .next()
            .and_then(|track| track.cover_url);
    }
    let Some(cover_url) = cover_url else {
        return Err(ProviderError::NotFound {
            what: "cover url",
        });
    };
    quality::validate_stream_url(&cover_url)?;
    let (http, cookie) = {
        let s = state.borrow();
        (s.http.clone(), s.api.cookie())
    };
    let cookie = media_cookie_for_url(&cover_url, cookie);
    let phase_timeout = Duration::from_secs(settings.effective_timeout_secs());
    let fetched = fetch_small_bytes(
        &http,
        &cover_url,
        cookie.as_deref(),
        phase_timeout,
        MAX_COVER_BYTES,
    )
    .await?;
    token.check()?;
    let Some(ext) = cache::sniff_image_ext(&fetched.bytes) else {
        return Err(ProviderError::UnsupportedFormat {
            format: "image".to_string(),
        });
    };
    let (path, size) = cache::store_cover(&cache, track_id, ext, &fetched.bytes)?;
    Ok(Response::Cover(CoverResult {
        track_id,
        path,
        file_type: ext.to_string(),
        size,
        cache_hit: false,
    }))
}

// ---------------------------------------------------------------------------
// Recommendation / daily / personal FM handlers
// ---------------------------------------------------------------------------

async fn handle_recommended_playlists(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    limit: u32,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    let limit = normalize_limit(limit, 30, 100);
    let api = state.borrow().api.clone();
    let q = Query::new().param("limit", &limit.to_string());
    let resp = api
        .personalized(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    Ok(Response::RecommendedPlaylists(
        parse::parse_recommended_playlists(&body, limit),
    ))
}

/// Whether a mapped error is a protocol/decoding/crypto failure that a
/// different CRIA crypto mode (weapi fallback) may avoid.
fn is_protocol_crypto_error(err: &ProviderError) -> bool {
    matches!(err, ProviderError::ProtocolError { code: None, .. })
}

async fn fetch_daily_songs_fallback(
    api: &ApiClient,
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
) -> Result<Value, ProviderError> {
    let resp = api
        .recommend_songs(&Query::new())
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))
}

async fn handle_daily_songs(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if !state.borrow().logged_in() {
        // Requires login: refuse locally before any network request.
        return Err(ProviderError::NotAuthenticated);
    }
    let api = state.borrow().api.clone();
    let first = api.recommend_songs_v1(&Query::new()).await;
    token.check()?;
    let body = match first {
        Ok(resp) => match parse::check_success_body(resp) {
            Ok(body) => body,
            Err(err) if is_protocol_crypto_error(&err) => {
                fetch_daily_songs_fallback(&api, state, emitter, token).await?
            }
            Err(err) => return Err(finalize_error(state, emitter, err)),
        },
        Err(err) => {
            let mapped = classify_ncm_error(state, emitter, err);
            if is_protocol_crypto_error(&mapped) {
                fetch_daily_songs_fallback(&api, state, emitter, token).await?
            } else {
                return Err(mapped);
            }
        }
    };
    let items = parse::parse_daily_songs(&body);
    let limit = items.len().min(u32::MAX as usize) as u32;
    Ok(Response::DailySongs(Page {
        items,
        total: None,
        limit,
        offset: 0,
        has_more: false,
    }))
}

async fn handle_personal_fm(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if !state.borrow().logged_in() {
        // Requires login: refuse locally before any network request.
        return Err(ProviderError::NotAuthenticated);
    }
    let api = state.borrow().api.clone();
    let resp = api
        .personal_fm(&Query::new())
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    let items = parse::parse_personal_fm(&body);
    let limit = items.len().min(u32::MAX as usize) as u32;
    Ok(Response::PersonalFm(Page {
        items,
        total: None,
        limit,
        offset: 0,
        has_more: false,
    }))
}

async fn handle_liked_songs(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if !state.borrow().logged_in() {
        // Requires login: refuse locally before any network request.
        return Err(ProviderError::NotAuthenticated);
    }
    let uid = resolve_current_uid(state, emitter, token).await?;
    let api = state.borrow().api.clone();
    let resp = api
        .likelist(&Query::new().param("uid", &uid.to_string()))
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    let body = parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    Ok(Response::LikedSongs(parse::parse_liked_ids(&body)))
}

async fn handle_set_song_like(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    track_id: i64,
    like: bool,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    if !state.borrow().logged_in() {
        // Requires login: refuse locally before any network request.
        return Err(ProviderError::NotAuthenticated);
    }
    if track_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "track_id",
            detail: "track id must be positive".to_string(),
        });
    }
    let uid = resolve_current_uid(state, emitter, token).await?;
    let api = state.borrow().api.clone();
    // CRIA treats only the string "false" as unlike; everything else likes.
    let q = Query::new()
        .param("id", &track_id.to_string())
        .param("uid", &uid.to_string())
        .param("like", if like { "true" } else { "false" });
    let resp = api
        .song_like(&q)
        .await
        .map_err(|err| classify_ncm_error(state, emitter, err))?;
    token.check()?;
    parse::check_success_body(resp).map_err(|err| finalize_error(state, emitter, err))?;
    Ok(Response::SongLike {
        track_id,
        liked: like,
    })
}

async fn handle_fetch_playlist_cover(
    state: &StateRef,
    _emitter: &Emitter,
    token: &CancelToken,
    playlist_id: i64,
    url: Option<String>,
    refresh: bool,
) -> Result<Response, ProviderError> {
    if playlist_id <= 0 {
        return Err(ProviderError::InvalidInput {
            field: "playlist_id",
            detail: "playlist id must be positive".to_string(),
        });
    }
    let (paths, settings) = {
        let s = state.borrow();
        (s.paths.clone(), s.settings.clone())
    };
    let cache = CacheLayout::new(&paths.cache_dir);
    if !refresh {
        // Non-empty cached playlist covers are served even while online is
        // disabled (same rule as track covers).
        if let Some((path, file_type)) = cache.find_playlist_cover(playlist_id) {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.file_type().is_file() && meta.len() > 0 {
                    return Ok(Response::PlaylistCover(PlaylistCover {
                        playlist_id,
                        path,
                        file_type,
                        size: meta.len(),
                        cache_hit: true,
                    }));
                }
            }
        }
    }
    ensure_enabled(state)?;
    let cover_url = url
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(cover_url) = cover_url else {
        // The UI always supplies cover_url; a cache miss without one is an
        // error rather than an extra playlist_detail network round-trip.
        return Err(ProviderError::NotFound {
            what: "playlist cover url",
        });
    };
    quality::validate_stream_url(&cover_url)?;
    let (http, cookie) = {
        let s = state.borrow();
        (s.http.clone(), s.api.cookie())
    };
    let cookie = media_cookie_for_url(&cover_url, cookie);
    let phase_timeout = Duration::from_secs(settings.effective_timeout_secs());
    let fetched = fetch_small_bytes(
        &http,
        &cover_url,
        cookie.as_deref(),
        phase_timeout,
        MAX_COVER_BYTES,
    )
    .await?;
    token.check()?;
    let Some(ext) = cache::infer_image_ext(&fetched.bytes, fetched.content_type.as_deref(), &cover_url)
    else {
        return Err(ProviderError::UnsupportedFormat {
            format: "image".to_string(),
        });
    };
    let (path, size) = cache::store_playlist_cover(&cache, playlist_id, ext, &fetched.bytes)?;
    Ok(Response::PlaylistCover(PlaylistCover {
        playlist_id,
        path,
        file_type: ext.to_string(),
        size,
        cache_hit: false,
    }))
}

// ---------------------------------------------------------------------------
// Auth handlers
// ---------------------------------------------------------------------------

fn fill_missing(account: &mut AccountSummary, fallback: &AccountSummary) {
    if account.uid.is_none() {
        account.uid = fallback.uid;
    }
    if account.nickname.is_none() {
        account.nickname = fallback.nickname.clone();
    }
    if account.avatar_url.is_none() {
        account.avatar_url = fallback.avatar_url.clone();
    }
    if account.vip.is_none() {
        account.vip = fallback.vip.clone();
    }
}

/// Fetch `user_account` + `vip_info_v2` (falling back to `vip_info`) with a
/// client that carries the new session. Failures are ignored so a login is not
/// lost because a secondary summary request failed.
async fn fetch_account_bundle(api: &ApiClient) -> AccountSummary {
    let mut account = AccountSummary::default();
    if let Ok(resp) = api.user_account(&Query::new()).await {
        if resp.business_code() == Some(200) {
            if let Some(parsed) = parse::extract_account(&resp.body) {
                account.merge_from(parsed);
            }
        }
    }
    let mut vip: Option<VipInfoHint> = None;
    if let Ok(resp) = api.vip_info_v2(&Query::new()).await {
        if resp.business_code() == Some(200) {
            let hint = parse::parse_vip_hint(&resp.body);
            if !hint.is_empty() {
                vip = Some(hint);
            }
        }
    }
    if vip.is_none() {
        if let Ok(resp) = api.vip_info(&Query::new()).await {
            if resp.business_code() == Some(200) {
                let hint = parse::parse_vip_hint(&resp.body);
                if !hint.is_empty() {
                    vip = Some(hint);
                }
            }
        }
    }
    account.vip = vip.or(account.vip);
    account
}

/// The login cookie comes either from the client's session jar (Set-Cookie
/// merged by CRIA) or from a `cookie` field in the response body.
fn extract_login_cookie(api: &ApiClient, body: Option<&Value>) -> Option<String> {
    if let Some(cookie) = api.cookie() {
        if parse::cookie_has_login(&cookie) {
            return Some(cookie);
        }
    }
    let raw = body.and_then(|value| value.get("cookie")).and_then(Value::as_str)?;
    let cleaned = parse::sanitize_cookie_input(raw).ok()?;
    if parse::cookie_has_login(&cleaned) {
        Some(cleaned)
    } else {
        None
    }
}

async fn complete_login(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    login_api: &ApiClient,
    body: Option<&Value>,
    fallback_account: Option<AccountSummary>,
) -> Result<AuthSnapshot, ProviderError> {
    token.check()?;
    let Some(cookie) = extract_login_cookie(login_api, body) else {
        return Err(ProviderError::LoginRejected {
            code: None,
            reason: "login did not return a session cookie".to_string(),
        });
    };
    if login_api.cookie().as_deref() != Some(cookie.as_str()) {
        login_api.set_cookie(&cookie);
    }
    let mut account = fetch_account_bundle(login_api).await;
    if let Some(fallback) = fallback_account {
        fill_missing(&mut account, &fallback);
    }
    token.check()?;
    let (paths, device_id) = {
        let s = state.borrow();
        (s.paths.clone(), s.device_id.clone())
    };
    let file = auth::AuthFile::new(cookie.clone(), device_id, account.clone());
    // Persist first: a storage failure leaves memory/session untouched.
    auth::save_auth(&paths.auth_path, &file)?;
    let snapshot = {
        let mut s = state.borrow_mut();
        s.api.set_cookie(&cookie);
        // Single source of truth: a successful login enables online.
        mark_logged_in(&mut s.settings);
        s.saved_cookie = Some(cookie);
        s.auth = AuthState::LoggedIn(account);
        s.auth_stamp = auth::auth_file_stamp(&paths.auth_path);
        s.auth_snapshot()
    };
    emitter.auth_changed(snapshot.clone());
    Ok(snapshot)
}

async fn handle_login_email(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    email: String,
    password: String,
) -> Result<Response, ProviderError> {
    let email = email.trim().to_string();
    if email.is_empty() || email.chars().any(char::is_control) {
        return Err(ProviderError::InvalidInput {
            field: "email",
            detail: "enter your account email or phone number".to_string(),
        });
    }
    if password.is_empty() {
        return Err(ProviderError::InvalidInput {
            field: "password",
            detail: "password must not be empty".to_string(),
        });
    }
    let api = {
        let s = state.borrow();
        fresh_api(&s)
    };
    let q = Query::new()
        .param("email", &email)
        .param("password", &password);
    let resp = match api.login(&q).await {
        Ok(resp) => resp,
        Err(NcmError::Api { code, msg }) => return Err(parse::map_login_code(code, &msg)),
        Err(NcmError::AuthRequired(msg)) => return Err(parse::map_login_code(301, &msg)),
        Err(err) => return Err(parse::map_ncm_error(err)),
    };
    token.check()?;
    let code = resp.business_code().or_else(|| parse::body_code(&resp.body));
    let message = parse::body_message(&resp.body);
    match code {
        Some(200) | None => {
            let fallback = parse::extract_account(&resp.body);
            let snapshot =
                complete_login(state, emitter, token, &api, Some(&resp.body), fallback).await?;
            Ok(Response::Auth(snapshot))
        }
        Some(code) => Err(parse::map_login_code(code, &message)),
    }
}

async fn handle_phone_send_code(
    state: &StateRef,
    token: &CancelToken,
    phone: String,
    country_code: String,
) -> Result<Response, ProviderError> {
    let phone: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if phone.len() < 5 {
        return Err(ProviderError::InvalidInput {
            field: "phone",
            detail: "enter a valid phone number".to_string(),
        });
    }
    let country = normalize_country_code(&country_code);
    let api = {
        let s = state.borrow();
        fresh_api(&s)
    };
    let q = Query::new()
        .param("phone", &phone)
        .param("ctcode", &country);
    let resp = match api.captcha_sent(&q).await {
        Ok(resp) => resp,
        Err(NcmError::Api { code, msg }) => return Err(parse::map_login_code(code, &msg)),
        Err(err) => return Err(parse::map_ncm_error(err)),
    };
    token.check()?;
    let code = resp
        .business_code()
        .or_else(|| parse::value_i64(resp.body.pointer("/data/code")))
        .or_else(|| parse::body_code(&resp.body));
    let message = parse::body_message(&resp.body);
    match code {
        Some(200) | None => Ok(Response::Ack),
        Some(503) => Err(ProviderError::RateLimited {
            retry_after_ms: None,
        }),
        Some(code) => Err(parse::map_login_code(code, &message)),
    }
}

async fn handle_phone_submit(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    phone: String,
    captcha: String,
    country_code: String,
) -> Result<Response, ProviderError> {
    let phone: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if phone.len() < 5 {
        return Err(ProviderError::InvalidInput {
            field: "phone",
            detail: "enter a valid phone number".to_string(),
        });
    }
    let captcha = captcha.trim().to_string();
    if captcha.is_empty() || captcha.chars().any(char::is_control) {
        return Err(ProviderError::InvalidInput {
            field: "captcha",
            detail: "enter the SMS verification code".to_string(),
        });
    }
    let country = normalize_country_code(&country_code);
    let api = {
        let s = state.borrow();
        fresh_api(&s)
    };
    let q = Query::new()
        .param("phone", &phone)
        .param("captcha", &captcha)
        .param("countrycode", &country);
    let resp = match api.login_cellphone(&q).await {
        Ok(resp) => resp,
        Err(NcmError::Api { code, msg }) => return Err(parse::map_login_code(code, &msg)),
        Err(NcmError::AuthRequired(msg)) => return Err(parse::map_login_code(301, &msg)),
        Err(err) => return Err(parse::map_ncm_error(err)),
    };
    token.check()?;
    let code = resp.business_code().or_else(|| parse::body_code(&resp.body));
    let message = parse::body_message(&resp.body);
    match code {
        Some(200) | None => {
            let fallback = parse::extract_account(&resp.body);
            let snapshot =
                complete_login(state, emitter, token, &api, Some(&resp.body), fallback).await?;
            Ok(Response::Auth(snapshot))
        }
        Some(code) => Err(parse::map_login_code(code, &message)),
    }
}

async fn handle_login_cookie(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    raw_cookie: String,
) -> Result<Response, ProviderError> {
    let cookie = parse::sanitize_cookie_input(&raw_cookie)?;
    let api = {
        let s = state.borrow();
        fresh_api(&s)
    };
    api.set_cookie(&cookie);
    let resp = match api.login_status(&Query::new()).await {
        Ok(resp) => resp,
        Err(NcmError::AuthRequired(_)) => {
            return Err(ProviderError::LoginRejected {
                code: Some(301),
                reason: "cookie is not signed in".to_string(),
            })
        }
        Err(err) => return Err(parse::map_ncm_error(err)),
    };
    token.check()?;
    let code = resp.business_code().or_else(|| parse::body_code(&resp.body));
    if let Some(code) = code {
        if code != 200 {
            return Err(ProviderError::LoginRejected {
                code: Some(code),
                reason: "cookie is not signed in".to_string(),
            });
        }
    }
    let Some(summary) = parse::extract_account(&resp.body) else {
        return Err(ProviderError::LoginRejected {
            code: Some(301),
            reason: "cookie is not signed in".to_string(),
        });
    };
    let snapshot = complete_login(
        state,
        emitter,
        token,
        &api,
        Some(&resp.body),
        Some(summary),
    )
    .await?;
    Ok(Response::Auth(snapshot))
}

fn build_qr_matrix(url: &str) -> Result<QrMatrix, ProviderError> {
    let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M)
        .map_err(|_| ProviderError::Internal {
            detail: "could not encode QR login code".to_string(),
        })?;
    let width = code.width();
    let modules: Vec<bool> = code
        .to_colors()
        .into_iter()
        .map(|color| color == qrcode::types::Color::Dark)
        .collect();
    if modules.len() != width * width {
        return Err(ProviderError::Internal {
            detail: "invalid QR matrix".to_string(),
        });
    }
    Ok(QrMatrix {
        width,
        height: width,
        modules,
    })
}

async fn handle_qr_start(
    state: &StateRef,
    token: &CancelToken,
) -> Result<Response, ProviderError> {
    let api = {
        let s = state.borrow();
        fresh_api(&s)
    };
    let key_body = parse::check_success_body(
        api.login_qr_key(&Query::new())
            .await
            .map_err(parse::map_ncm_error)?,
    )?;
    token.check()?;
    let Some(key) = parse::value_str(key_body.get("unikey")).map(str::to_string) else {
        return Err(ProviderError::ProtocolError {
            code: None,
            detail: "login service did not return a QR key".to_string(),
        });
    };
    let create_body = parse::check_success_body(
        api.login_qr_create(&Query::new().param("key", &key))
            .await
            .map_err(parse::map_ncm_error)?,
    )?;
    token.check()?;
    let Some(url) = parse::value_str(create_body.pointer("/data/qrurl")).map(str::to_string) else {
        return Err(ProviderError::ProtocolError {
            code: None,
            detail: "login service did not return a QR url".to_string(),
        });
    };
    let matrix = build_qr_matrix(&url)?;
    {
        let mut s = state.borrow_mut();
        s.qr_sessions.retain(|pending| pending.key != key);
        while s.qr_sessions.len() >= MAX_QR_SESSIONS {
            s.qr_sessions.remove(0);
        }
        s.qr_sessions.push(PendingQr {
            key: key.clone(),
            api,
            created_at: Instant::now(),
        });
    }
    Ok(Response::LoginQrStart(QrLoginStart { key, url, matrix }))
}

async fn handle_qr_poll(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
    key: String,
) -> Result<Response, ProviderError> {
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err(ProviderError::InvalidInput {
            field: "key",
            detail: "QR login key must not be empty".to_string(),
        });
    }
    let qr_api = {
        let s = state.borrow();
        s.qr_sessions
            .iter()
            .find(|pending| pending.key == key)
            .map(|pending| pending.api.clone())
    };
    let Some(qr_api) = qr_api else {
        return Err(ProviderError::NotFound {
            what: "QR login session",
        });
    };
    let resp = match qr_api.login_qr_check(&Query::new().param("key", &key)).await {
        Ok(resp) => resp,
        Err(err) => return Err(parse::map_ncm_error(err)),
    };
    token.check()?;
    let code = resp
        .business_code()
        .or_else(|| parse::body_code(&resp.body))
        .unwrap_or(0);
    let raw_message = parse::body_message(&resp.body);
    let message = if raw_message.is_empty() {
        None
    } else {
        Some(raw_message)
    };
    let poll_state = parse::parse_qr_state(code);
    match poll_state {
        QrPollState::Expired => {
            {
                let mut s = state.borrow_mut();
                s.qr_sessions.retain(|pending| pending.key != key);
            }
            Ok(Response::LoginQr(QrPollOutcome {
                state: QrPollState::Expired,
                message,
                auth: None,
            }))
        }
        QrPollState::WaitingScan | QrPollState::WaitingConfirm => {
            Ok(Response::LoginQr(QrPollOutcome {
                state: poll_state,
                message,
                auth: None,
            }))
        }
        QrPollState::Authorized => {
            let fallback = parse::extract_account(&resp.body);
            let result =
                complete_login(state, emitter, token, &qr_api, Some(&resp.body), fallback).await;
            {
                let mut s = state.borrow_mut();
                s.qr_sessions.retain(|pending| pending.key != key);
            }
            match result {
                Ok(snapshot) => Ok(Response::LoginQr(QrPollOutcome {
                    state: QrPollState::Authorized,
                    message,
                    auth: Some(snapshot),
                })),
                Err(err) => Err(err),
            }
        }
        QrPollState::Unknown(other) => Err(ProviderError::ProtocolError {
            code: Some(other),
            detail: "unexpected QR login state".to_string(),
        }),
    }
}

async fn handle_refresh_account(
    state: &StateRef,
    emitter: &Emitter,
    token: &CancelToken,
) -> Result<Response, ProviderError> {
    ensure_enabled(state)?;
    let (api, paths, has_session) = {
        let s = state.borrow();
        (s.api.clone(), s.paths.clone(), s.logged_in())
    };
    if !has_session {
        let snapshot = state.borrow().auth_snapshot();
        return Ok(Response::Auth(snapshot));
    }
    let resp = match api.login_status(&Query::new()).await {
        Ok(resp) => Some(resp),
        Err(NcmError::AuthRequired(_)) => None,
        Err(err) => return Err(parse::map_ncm_error(err)),
    };
    token.check()?;
    let summary = resp.as_ref().and_then(|resp| {
        let code = resp.business_code().or_else(|| parse::body_code(&resp.body));
        if code == Some(200) {
            parse::extract_account(&resp.body)
        } else {
            None
        }
    });
    let Some(mut account) = summary else {
        let snapshot = {
            let mut s = state.borrow_mut();
            let prev = match &s.auth {
                AuthState::LoggedIn(account) | AuthState::Expired(account) => {
                    Some(account.clone())
                }
                AuthState::LoggedOut => None,
            };
            s.auth = match prev {
                Some(account) => AuthState::Expired(account),
                None => AuthState::LoggedOut,
            };
            s.auth_snapshot()
        };
        emitter.auth_changed(snapshot.clone());
        return Ok(Response::Auth(snapshot));
    };
    let bundle = fetch_account_bundle(&api).await;
    token.check()?;
    // Prefer fresh bundle values where present, keeping login_status fields as fallback.
    let mut merged = bundle;
    fill_missing(&mut merged, &account);
    account = merged;
    let cookie = api
        .cookie()
        .filter(|value| parse::cookie_has_login(value))
        .or_else(|| {
            let s = state.borrow();
            s.saved_cookie.clone()
        });
    let Some(cookie) = cookie else {
        return Err(ProviderError::NotAuthenticated);
    };
    let file = auth::AuthFile::new(
        cookie.clone(),
        {
            let s = state.borrow();
            s.device_id.clone()
        },
        account.clone(),
    );
    let save_result = auth::save_auth(&paths.auth_path, &file);
    let snapshot = {
        let mut s = state.borrow_mut();
        s.saved_cookie = Some(cookie);
        s.auth = AuthState::LoggedIn(account);
        s.auth_stamp = auth::auth_file_stamp(&paths.auth_path);
        s.auth_snapshot()
    };
    emitter.auth_changed(snapshot.clone());
    save_result?;
    Ok(Response::Auth(snapshot))
}
