//! Client side of the session protocol: connect + handshake, typed requests
//! and an event subscription queue (docs/ymp.md section 3.1-3.2).
//!
//! A background reader thread feeds an mpsc channel; events that arrive while
//! a request is waiting are buffered so callers never lose broadcast updates.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::Paths;
use super::protocol::*;
use super::server::{read_line_limited, send_message};

/// Timeout for online catalog/login/account RPCs (the worker's per-request
/// timeout is 15 s; the extra headroom avoids false client timeouts).
pub const ONLINE_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for long online operations: cache audio, downloads and cache
/// sweeps (progress events renew the actor's pending deadline).
pub const ONLINE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

/// Response timeout contract for one RPC command:
/// - `online_cache_audio`, `online_download_audio`, `online_cleanup_cache`,
///   `online_clear_cache`, `online_clear_downloads` → 300 s;
/// - other `online_*` commands → 60 s;
/// - all non-online commands → the existing default 10 s timeout.
pub fn online_timeout_for(command: &RpcCommand) -> Duration {
    match command {
        RpcCommand::OnlineCacheAudio { .. }
        | RpcCommand::OnlineDownloadAudio { .. }
        | RpcCommand::OnlineCleanupCache
        | RpcCommand::OnlineClearCache
        | RpcCommand::OnlineClearDownloads { .. } => ONLINE_TRANSFER_TIMEOUT,
        RpcCommand::OnlineStatus
        | RpcCommand::OnlineAuthState
        | RpcCommand::OnlineSetEnabled { .. }
        | RpcCommand::OnlineSetQuality { .. }
        | RpcCommand::OnlinePlay { .. }
        | RpcCommand::OnlineRefreshAccount
        | RpcCommand::OnlineLogout
        | RpcCommand::OnlineLoginQrStart
        | RpcCommand::OnlineLoginQrPoll { .. }
        | RpcCommand::OnlineLoginQrCancel { .. }
        | RpcCommand::OnlineLoginEmail { .. }
        | RpcCommand::OnlineLoginPhoneSendCode { .. }
        | RpcCommand::OnlineLoginPhoneSubmit { .. }
        | RpcCommand::OnlineLoginCookie { .. }
        | RpcCommand::OnlineSearch { .. }
        | RpcCommand::OnlineUserPlaylists { .. }
        | RpcCommand::OnlineRecommendPlaylists { .. }
        | RpcCommand::OnlineDailySongs { .. }
        | RpcCommand::OnlinePersonalFm
        | RpcCommand::OnlineLikedSongs
        | RpcCommand::OnlineSetSongLike { .. }
        | RpcCommand::OnlinePlaylistDetail { .. }
        | RpcCommand::OnlinePlaylistTracks { .. }
        | RpcCommand::OnlineAlbum { .. }
        | RpcCommand::OnlineArtist { .. }
        | RpcCommand::OnlineArtistSongs { .. }
        | RpcCommand::OnlineArtistAlbums { .. }
        | RpcCommand::OnlineResolveAudio { .. }
        | RpcCommand::OnlineLyrics { .. }
        | RpcCommand::OnlineCover { .. }
        | RpcCommand::OnlinePlaylistCover { .. } => ONLINE_READ_TIMEOUT,
        _ => request_timeout(),
    }
}

/// Client-side failures. exit_code() maps them to CLI exit codes:
/// 0 success, 1 runtime/protocol, 2 usage (RPC invalid_argument), 3 no session.
#[derive(Debug)]
pub enum ClientError {
    /// Socket missing or connection refused: no running session (exit 3).
    NoSession { session: String, socket: PathBuf },
    /// Handshake rejected because the server speaks another protocol (exit 1).
    ProtocolMismatch {
        client: u32,
        server: u32,
        server_version: Option<String>,
        message: String,
    },
    Protocol(String),
    Io(io::Error),
    Timeout(Duration),
    Disconnected { session: String, reason: String },
    /// Server returned ok=false (exit code from the RPC error code).
    Rpc(RpcError),
}

impl ClientError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::NoSession { .. } => exit_code::NO_SESSION,
            Self::Rpc(error) => error.exit_code(),
            _ => exit_code::RUNTIME,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::NoSession { .. } => ErrorCode::NoSession.as_str(),
            Self::ProtocolMismatch { .. } => ErrorCode::ProtocolMismatch.as_str(),
            Self::Protocol(_) => ErrorCode::ProtocolError.as_str(),
            Self::Io(_) | Self::Timeout(_) | Self::Disconnected { .. } => "io",
            Self::Rpc(error) => error.code.as_str(),
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NoSession { session, socket } => format!(
                "no running session {session:?} (socket {}); start ymp to create it",
                socket.display()
            ),
            Self::ProtocolMismatch {
                client,
                server,
                server_version,
                message,
            } => {
                let version = server_version
                    .as_deref()
                    .map(|v| format!(" (ymp {v})"))
                    .unwrap_or_default();
                format!(
                    "protocol mismatch: client protocol {client}, server protocol {server}{version}: {message}"
                )
            }
            Self::Protocol(message) => message.clone(),
            Self::Io(error) => error.to_string(),
            Self::Timeout(duration) => {
                format!("request timed out after {} ms", duration.as_millis())
            }
            Self::Disconnected { session, reason } => {
                format!("session {session:?} connection closed: {reason}")
            }
            Self::Rpc(error) => error.to_string(),
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

enum Incoming {
    Message(ServerMessage),
    Closed(Option<String>),
}

/// Connected and handshaked session client. Drop closes the connection.
pub struct SessionClient {
    session: String,
    writer: UnixStream,
    inbox: Receiver<Incoming>,
    reader_thread: Option<JoinHandle<()>>,
    hello: ServerHello,
    next_id: u64,
    pending: VecDeque<SessionEvent>,
    closed: Option<String>,
}

impl SessionClient {
    /// Connect to the named session with the default handshake timeout.
    pub fn connect(paths: &Paths, session: &str, role: ClientRole) -> Result<Self, ClientError> {
        let socket = paths.session_socket(session);
        Self::connect_to_socket(&socket, session, role, handshake_timeout())
    }

    /// Connect with an explicit handshake timeout (used by launchers and
    /// session discovery to avoid stalling on wedged sockets).
    pub fn connect_timeout(
        paths: &Paths,
        session: &str,
        role: ClientRole,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let socket = paths.session_socket(session);
        Self::connect_to_socket(&socket, session, role, timeout)
    }

    pub fn connect_ui(paths: &Paths, session: &str) -> Result<Self, ClientError> {
        Self::connect(paths, session, ClientRole::Ui)
    }

    pub fn connect_ctl(paths: &Paths, session: &str) -> Result<Self, ClientError> {
        Self::connect(paths, session, ClientRole::Ctl)
    }

    /// Connect directly to a Unix socket path (session discovery scans the
    /// run directory and may know the socket path already).
    pub fn connect_to_socket(
        socket: &Path,
        session: &str,
        role: ClientRole,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ClientError::NoSession {
                session: session.to_string(),
                socket: socket.to_path_buf(),
            },
            _ => ClientError::Io(e),
        })?;
        let mut writer = stream.try_clone().map_err(ClientError::Io)?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(ClientError::Io)?;
        let hello = ClientMessage::Hello(ClientHello {
            v: PROTOCOL_VERSION,
            protocol: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_string(),
            role,
        });
        send_message(&mut writer, &hello).map_err(|e| {
            ClientError::Disconnected {
                session: session.to_string(),
                reason: format!("handshake write failed: {e}"),
            }
        })?;
        let mut reader = BufReader::new(stream);
        let line = match read_line_limited(&mut reader, MAX_MESSAGE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => {
                return Err(ClientError::Protocol(
                    "connection closed during handshake".to_string(),
                ))
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(ClientError::Protocol(format!(
                    "handshake timed out after {} ms",
                    timeout.as_millis()
                )))
            }
            Err(e) => return Err(ClientError::Io(e)),
        };
        let reply: ServerMessage = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("invalid handshake reply: {e}")))?;
        let hello_reply = match reply {
            ServerMessage::HelloOk(hello) => {
                if hello.v != PROTOCOL_VERSION || hello.protocol != PROTOCOL_VERSION {
                    return Err(ClientError::ProtocolMismatch {
                        client: PROTOCOL_VERSION,
                        server: hello.protocol,
                        server_version: Some(hello.app_version.clone()),
                        message: format!(
                            "server speaks protocol {} (v {}); this client speaks protocol {}",
                            hello.protocol, hello.v, PROTOCOL_VERSION
                        ),
                    });
                }
                hello
            }
            ServerMessage::HelloError(error) => {
                if error.error.code == ErrorCode::ProtocolMismatch {
                    return Err(ClientError::ProtocolMismatch {
                        client: PROTOCOL_VERSION,
                        server: error.protocol,
                        server_version: Some(error.app_version),
                        message: error.error.message,
                    });
                }
                return Err(ClientError::Protocol(error.error.message));
            }
            other => {
                return Err(ClientError::Protocol(format!(
                    "unexpected handshake reply: {other:?}"
                )))
            }
        };
        reader
            .get_ref()
            .set_read_timeout(None)
            .map_err(ClientError::Io)?;
        let (inbox_tx, inbox_rx) = mpsc::channel::<Incoming>();
        let reader_session = session.to_string();
        let reader_thread = thread::Builder::new()
            .name(format!("ymp-client-{session}"))
            .spawn(move || client_reader_loop(reader, inbox_tx, reader_session))
            .map_err(ClientError::Io)?;
        Ok(Self {
            session: session.to_string(),
            writer,
            inbox: inbox_rx,
            reader_thread: Some(reader_thread),
            hello: hello_reply,
            next_id: 1,
            pending: VecDeque::new(),
            closed: None,
        })
    }

    /// Handshake acceptance returned by the server (includes initial status).
    pub fn hello(&self) -> &ServerHello {
        &self.hello
    }

    pub fn session_name(&self) -> &str {
        &self.session
    }

    pub fn role(&self) -> ClientRole {
        self.hello.role
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    /// Send a request and wait for its response. Ordinary session commands use
    /// the default 10 s timeout; online commands use [`online_timeout_for`]
    /// (60 s for catalog/login/account, 300 s for transfers and cache sweeps)
    /// so they do not falsely time out before the worker's own 15 s request
    /// timeout / transfer budget.
    pub fn request(&mut self, command: RpcCommand) -> Result<RpcResult, ClientError> {
        let timeout = online_timeout_for(&command);
        self.request_timeout(command, timeout)
    }

    /// Send a request with an explicit response timeout.
    pub fn request_timeout(
        &mut self,
        command: RpcCommand,
        timeout: Duration,
    ) -> Result<RpcResult, ClientError> {
        if let Some(reason) = &self.closed {
            return Err(ClientError::Disconnected {
                session: self.session.clone(),
                reason: reason.clone(),
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        let message = ClientMessage::Request(SessionRequest::new(Some(id), command));
        send_message(&mut self.writer, &message).map_err(|e| ClientError::Disconnected {
            session: self.session.clone(),
            reason: format!("write failed: {e}"),
        })?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ClientError::Timeout(timeout));
            }
            match self.inbox.recv_timeout(remaining) {
                Ok(Incoming::Message(ServerMessage::Response(response))) => {
                    if response.id != Some(id) {
                        continue;
                    }
                    if response.v != PROTOCOL_VERSION {
                        return Err(ClientError::ProtocolMismatch {
                            client: PROTOCOL_VERSION,
                            server: response.v,
                            server_version: None,
                            message: "response carries a different protocol version".to_string(),
                        });
                    }
                    if response.ok {
                        return response.result.ok_or_else(|| {
                            ClientError::Protocol(
                                "ok response without a result payload".to_string(),
                            )
                        });
                    }
                    return Err(ClientError::Rpc(response.error.unwrap_or_else(|| {
                        RpcError::new(ErrorCode::Internal, "server error without details")
                    })));
                }
                Ok(Incoming::Message(ServerMessage::Event(event))) => {
                    self.pending.push_back(event);
                }
                Ok(Incoming::Message(_)) => {}
                Ok(Incoming::Closed(reason)) => {
                    let reason = reason.unwrap_or_else(|| "connection closed".to_string());
                    self.closed = Some(reason.clone());
                    return Err(ClientError::Disconnected {
                        session: self.session.clone(),
                        reason,
                    });
                }
                Err(RecvTimeoutError::Timeout) => return Err(ClientError::Timeout(timeout)),
                Err(RecvTimeoutError::Disconnected) => {
                    let reason = "connection closed".to_string();
                    self.closed = Some(reason.clone());
                    return Err(ClientError::Disconnected {
                        session: self.session.clone(),
                        reason,
                    });
                }
            }
        }
    }

    /// Request and expect an Ack result, returning its optional message.
    pub fn request_ack(&mut self, command: RpcCommand) -> Result<Option<String>, ClientError> {
        match self.request(command)? {
            RpcResult::Ack { message } => Ok(message),
            other => Err(ClientError::Protocol(format!(
                "expected ack result, got {other:?}"
            ))),
        }
    }

    /// status --json equivalent: returns the typed StatusSnapshot.
    pub fn status(&mut self) -> Result<StatusSnapshot, ClientError> {
        match self.request(RpcCommand::Status { json: true })? {
            RpcResult::Status(status) => Ok(status),
            other => Err(ClientError::Protocol(format!(
                "expected status result, got {other:?}"
            ))),
        }
    }

    /// queue list equivalent: returns the typed QueueSnapshot.
    pub fn queue_snapshot(&mut self) -> Result<QueueSnapshot, ClientError> {
        match self.request(RpcCommand::Queue {
            action: QueueAction::List,
        })? {
            RpcResult::Queue(queue) => Ok(queue),
            other => Err(ClientError::Protocol(format!(
                "expected queue result, got {other:?}"
            ))),
        }
    }

    /// library equivalent: full browsing-library snapshot (read-only).
    pub fn library(&mut self) -> Result<LibraryView, ClientError> {
        match self.request(RpcCommand::Library)? {
            RpcResult::Library(view) => Ok(view),
            other => Err(ClientError::Protocol(format!(
                "expected library result, got {other:?}"
            ))),
        }
    }

    /// `set_equalizer`: apply a 10-band equalizer snapshot at runtime.
    ///
    /// Local fast command (default request timeout). The daemon validates the
    /// value (finite, within ±12 dB, known preset name), never writes
    /// config.toml and echoes the applied snapshot back; invalid values return
    /// `ClientError::Rpc` with `ErrorCode::InvalidArgument` and are not
    /// forwarded to the audio engine.
    pub fn set_equalizer(&mut self, equalizer: &EqualizerDto) -> Result<EqualizerDto, ClientError> {
        let command = RpcCommand::SetEqualizer {
            equalizer: equalizer.clone(),
        };
        match self.request(command)? {
            RpcResult::Equalizer(applied) => Ok(applied),
            other => Err(ClientError::Protocol(format!(
                "expected equalizer result, got {other:?}"
            ))),
        }
    }

    // ---- Online provider typed helpers (protocol v2) -------------------
    //
    // These wrap the `online_*` RpcCommands. Their timeouts are selected by
    // `online_timeout_for` inside `request()`: 60 s for catalog/login/account
    // helpers and 300 s for `online_cache_audio`, `online_download_audio`,
    // `online_cleanup_cache`, `online_clear_cache` and `online_clear_downloads`.
    // Callers that need a custom budget can still use `request_timeout`.

    /// `online_status`: provider/account/cache status (read-only, local).
    pub fn online_status(&mut self) -> Result<OnlineStatusDto, ClientError> {
        let result = self.request(RpcCommand::OnlineStatus);
        expect_online_variant(result, "online_status", |r| match r {
            RpcResult::OnlineStatus(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_auth_state`: latest auth snapshot (no network, no worker start).
    pub fn online_auth_state(&mut self) -> Result<OnlineAuthSnapshotDto, ClientError> {
        let result = self.request(RpcCommand::OnlineAuthState);
        expect_online_variant(result, "online_auth", |r| match r {
            RpcResult::OnlineAuth(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_set_enabled`: toggle + persist `providers.netease.enabled`.
    pub fn online_set_enabled(&mut self, enabled: bool) -> Result<OnlineStatusDto, ClientError> {
        let result = self.request(RpcCommand::OnlineSetEnabled { enabled });
        expect_online_variant(result, "online_status", |r| match r {
            RpcResult::OnlineStatus(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_set_quality`: change + persist `providers.netease.quality`.
    pub fn online_set_quality(
        &mut self,
        quality: OnlineQuality,
    ) -> Result<OnlineStatusDto, ClientError> {
        let result = self.request(RpcCommand::OnlineSetQuality { quality });
        expect_online_variant(result, "online_status", |r| match r {
            RpcResult::OnlineStatus(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_set_prefs`: update runtime online preferences in the daemon
    /// (prefetch_next, cache_max_mb, cache_max_age_days, clean_on_startup,
    /// add_to_library). Only `Some` fields are applied; the daemon does not
    /// write config.toml (callers persist through the config writers) and a
    /// stopped online worker is never started. Returns the updated status.
    pub fn online_set_prefs(
        &mut self,
        prefetch_next: Option<bool>,
        cache_max_mb: Option<u32>,
        cache_max_age_days: Option<u32>,
        clean_on_startup: Option<bool>,
        add_to_library: Option<bool>,
    ) -> Result<OnlineStatusDto, ClientError> {
        let result = self.request(RpcCommand::OnlineSetPrefs {
            prefetch_next,
            cache_max_mb,
            cache_max_age_days,
            clean_on_startup,
            add_to_library,
        });
        expect_online_variant(result, "online_status", |r| match r {
            RpcResult::OnlineStatus(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_refresh_account`: validate the stored session (network).
    pub fn online_refresh_account(&mut self) -> Result<OnlineAuthSnapshotDto, ClientError> {
        let result = self.request(RpcCommand::OnlineRefreshAccount);
        expect_online_variant(result, "online_auth", |r| match r {
            RpcResult::OnlineAuth(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_logout`: clear credentials and disable online.
    pub fn online_logout(&mut self) -> Result<OnlineAuthSnapshotDto, ClientError> {
        let result = self.request(RpcCommand::OnlineLogout);
        expect_online_variant(result, "online_auth", |r| match r {
            RpcResult::OnlineAuth(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_login_qr_start`: QR key + URL + renderable matrix.
    pub fn online_login_qr_start(&mut self) -> Result<OnlineLoginQrStartDto, ClientError> {
        let result = self.request(RpcCommand::OnlineLoginQrStart);
        expect_online_variant(result, "online_login_qr_start", |r| match r {
            RpcResult::OnlineLoginQrStart(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_login_qr_poll`: poll one QR state (800/801/802/803).
    pub fn online_login_qr_poll(
        &mut self,
        key: &str,
    ) -> Result<OnlineLoginQrPollDto, ClientError> {
        let command = RpcCommand::OnlineLoginQrPoll {
            key: SecretString::new(key),
        };
        let result = self.request(command);
        expect_online_variant(result, "online_login_qr_poll", |r| match r {
            RpcResult::OnlineLoginQrPoll(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_login_qr_cancel`: forget one pending QR session (None = all).
    pub fn online_login_qr_cancel(&mut self, key: Option<&str>) -> Result<(), ClientError> {
        let command = RpcCommand::OnlineLoginQrCancel {
            key: key.map(SecretString::new),
        };
        let result = self.request(command);
        expect_online_variant(result, "ack", |r| match r {
            RpcResult::Ack { .. } => Ok(()),
            other => Err(other),
        })
    }

    /// `online_login_email`: email/phone + password login.
    pub fn online_login_email(
        &mut self,
        email: &str,
        password: &str,
    ) -> Result<OnlineAuthSnapshotDto, ClientError> {
        let command = RpcCommand::OnlineLoginEmail {
            email: email.to_string(),
            password: SecretString::new(password),
        };
        let result = self.request(command);
        expect_online_variant(result, "online_auth", |r| match r {
            RpcResult::OnlineAuth(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_login_phone_send_code`: request the SMS captcha.
    pub fn online_login_phone_send_code(
        &mut self,
        phone: &str,
        country_code: &str,
    ) -> Result<(), ClientError> {
        let command = RpcCommand::OnlineLoginPhoneSendCode {
            phone: SecretString::new(phone),
            country_code: country_code.to_string(),
        };
        let result = self.request(command);
        expect_online_variant(result, "ack", |r| match r {
            RpcResult::Ack { .. } => Ok(()),
            other => Err(other),
        })
    }

    /// `online_login_phone_submit`: phone + SMS captcha login.
    pub fn online_login_phone_submit(
        &mut self,
        phone: &str,
        captcha: &str,
        country_code: &str,
    ) -> Result<OnlineAuthSnapshotDto, ClientError> {
        let command = RpcCommand::OnlineLoginPhoneSubmit {
            phone: SecretString::new(phone),
            captcha: SecretString::new(captcha),
            country_code: country_code.to_string(),
        };
        let result = self.request(command);
        expect_online_variant(result, "online_auth", |r| match r {
            RpcResult::OnlineAuth(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_login_cookie`: import a session cookie.
    pub fn online_login_cookie(
        &mut self,
        cookie: &str,
    ) -> Result<OnlineAuthSnapshotDto, ClientError> {
        let command = RpcCommand::OnlineLoginCookie {
            cookie: SecretString::new(cookie),
        };
        let result = self.request(command);
        expect_online_variant(result, "online_auth", |r| match r {
            RpcResult::OnlineAuth(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_search`: cloud search across songs/albums/artists/playlists.
    pub fn online_search(
        &mut self,
        query: &str,
        kind: OnlineSearchKind,
        limit: u32,
        offset: u32,
    ) -> Result<OnlineSearchResultDto, ClientError> {
        let command = RpcCommand::OnlineSearch {
            query: query.to_string(),
            kind,
            limit,
            offset,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_search", |r| match r {
            RpcResult::OnlineSearch(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_user_playlists`: created + subscribed playlists.
    pub fn online_user_playlists(
        &mut self,
        uid: Option<i64>,
        limit: u32,
        offset: u32,
    ) -> Result<OnlinePage<OnlinePlaylistDto>, ClientError> {
        let command = RpcCommand::OnlineUserPlaylists { uid, limit, offset };
        let result = self.request(command);
        expect_online_variant(result, "online_user_playlists", |r| match r {
            RpcResult::OnlineUserPlaylists(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_recommend_playlists`: personalized recommended playlists.
    pub fn online_recommend_playlists(
        &mut self,
        limit: u32,
    ) -> Result<OnlinePage<OnlinePlaylistDto>, ClientError> {
        let command = RpcCommand::OnlineRecommendPlaylists { limit };
        let result = self.request(command);
        expect_online_variant(result, "online_recommend_playlists", |r| match r {
            RpcResult::OnlineRecommendPlaylists(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_daily_songs`: daily recommended songs (requires login).
    pub fn online_daily_songs(
        &mut self,
        refresh: bool,
    ) -> Result<OnlinePage<OnlineTrackDto>, ClientError> {
        let command = RpcCommand::OnlineDailySongs { refresh };
        let result = self.request(command);
        expect_online_variant(result, "online_daily_songs", |r| match r {
            RpcResult::OnlineDailySongs(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_personal_fm`: personal FM tracks (requires login).
    pub fn online_personal_fm(&mut self) -> Result<OnlinePage<OnlineTrackDto>, ClientError> {
        let result = self.request(RpcCommand::OnlinePersonalFm);
        expect_online_variant(result, "online_personal_fm", |r| match r {
            RpcResult::OnlinePersonalFm(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_liked_songs`: current user's liked song ids (requires login).
    pub fn online_liked_songs(&mut self) -> Result<OnlineLikedSongsDto, ClientError> {
        let result = self.request(RpcCommand::OnlineLikedSongs);
        expect_online_variant(result, "online_liked_songs", |r| match r {
            RpcResult::OnlineLikedSongs(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_set_song_like`: like or unlike one track (requires login).
    pub fn online_set_song_like(
        &mut self,
        track_id: i64,
        like: bool,
    ) -> Result<OnlineSongLikeDto, ClientError> {
        let command = RpcCommand::OnlineSetSongLike { track_id, like };
        let result = self.request(command);
        expect_online_variant(result, "online_set_song_like", |r| match r {
            RpcResult::OnlineSongLike(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_playlist_detail`: playlist summary + inline tracks + id list.
    pub fn online_playlist_detail(
        &mut self,
        id: i64,
    ) -> Result<OnlinePlaylistDetailDto, ClientError> {
        let result = self.request(RpcCommand::OnlinePlaylistDetail { playlist_id: id });
        expect_online_variant(result, "online_playlist_detail", |r| match r {
            RpcResult::OnlinePlaylistDetail(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_playlist_tracks`: one page of playlist tracks.
    pub fn online_playlist_tracks(
        &mut self,
        id: i64,
        limit: u32,
        offset: u32,
    ) -> Result<OnlinePage<OnlineTrackDto>, ClientError> {
        let command = RpcCommand::OnlinePlaylistTracks {
            playlist_id: id,
            limit,
            offset,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_playlist_tracks", |r| match r {
            RpcResult::OnlinePlaylistTracks(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_album`: album detail with songs.
    pub fn online_album(&mut self, id: i64) -> Result<OnlineAlbumDto, ClientError> {
        let result = self.request(RpcCommand::OnlineAlbum { album_id: id });
        expect_online_variant(result, "online_album", |r| match r {
            RpcResult::OnlineAlbum(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_artist`: artist detail with hot songs.
    pub fn online_artist(&mut self, id: i64) -> Result<OnlineArtistDetailDto, ClientError> {
        let result = self.request(RpcCommand::OnlineArtist { artist_id: id });
        expect_online_variant(result, "online_artist", |r| match r {
            RpcResult::OnlineArtist(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_artist_songs`: artist songs page.
    pub fn online_artist_songs(
        &mut self,
        id: i64,
        limit: u32,
        offset: u32,
        order: OnlineArtistOrder,
    ) -> Result<OnlinePage<OnlineTrackDto>, ClientError> {
        let command = RpcCommand::OnlineArtistSongs {
            artist_id: id,
            limit,
            offset,
            order,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_artist_songs", |r| match r {
            RpcResult::OnlineArtistSongs(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_artist_albums`: artist albums page.
    pub fn online_artist_albums(
        &mut self,
        id: i64,
        limit: u32,
        offset: u32,
    ) -> Result<OnlinePage<OnlineAlbumSummaryDto>, ClientError> {
        let command = RpcCommand::OnlineArtistAlbums {
            artist_id: id,
            limit,
            offset,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_artist_albums", |r| match r {
            RpcResult::OnlineArtistAlbums(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_play`: add remote tracks to the queue (replace/next/append).
    pub fn online_play(
        &mut self,
        action: OnlineQueueAction,
        tracks: Vec<OnlineTrackDto>,
        index: Option<usize>,
        autoplay: bool,
    ) -> Result<OnlineQueueResult, ClientError> {
        let command = RpcCommand::OnlinePlay {
            action,
            tracks,
            index,
            autoplay,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_queue", |r| match r {
            RpcResult::OnlineQueue(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_resolve_audio`: resolved audio metadata (no signed URL).
    pub fn online_resolve_audio(
        &mut self,
        id: i64,
        quality: Option<OnlineQuality>,
    ) -> Result<OnlineAudioDto, ClientError> {
        let result = self.request(RpcCommand::OnlineResolveAudio { track_id: id, quality });
        expect_online_variant(result, "online_audio", |r| match r {
            RpcResult::OnlineAudio(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_cache_audio`: local cache path of a cached/fetched track.
    pub fn online_cache_audio(
        &mut self,
        id: i64,
        quality: Option<OnlineQuality>,
        track: Option<OnlineTrackDto>,
    ) -> Result<OnlineCachedAudioDto, ClientError> {
        let result = self.request(RpcCommand::OnlineCacheAudio {
            track_id: id,
            quality,
            track,
        });
        expect_online_variant(result, "online_cached_audio", |r| match r {
            RpcResult::OnlineCachedAudio(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_download_audio`: save to downloads/netease/... (original
    /// format; AAC transcode is a W4 placeholder returning OnlineUnsupported).
    pub fn online_download_audio(
        &mut self,
        track: OnlineTrackDto,
        quality: Option<OnlineQuality>,
        include_cover: bool,
        include_lyrics: bool,
    ) -> Result<OnlineDownloadDto, ClientError> {
        let command = RpcCommand::OnlineDownloadAudio {
            track,
            quality,
            include_cover,
            include_lyrics,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_download", |r| match r {
            RpcResult::OnlineDownload(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_lyrics`: raw lrc/yrc/tlyric/ytlrc for W2 parsing.
    pub fn online_lyrics(
        &mut self,
        id: i64,
        refresh: bool,
    ) -> Result<OnlineLyricsDto, ClientError> {
        let result = self.request(RpcCommand::OnlineLyrics { track_id: id, refresh });
        expect_online_variant(result, "online_lyrics", |r| match r {
            RpcResult::OnlineLyrics(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_cover`: cached cover file path.
    pub fn online_cover(
        &mut self,
        id: i64,
        url: Option<&str>,
        refresh: bool,
    ) -> Result<OnlineCoverDto, ClientError> {
        let command = RpcCommand::OnlineCover {
            track_id: id,
            url: url.map(str::to_string),
            refresh,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_cover", |r| match r {
            RpcResult::OnlineCover(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_playlist_cover`: cached playlist cover file path.
    pub fn online_playlist_cover(
        &mut self,
        playlist_id: i64,
        url: Option<&str>,
        refresh: bool,
    ) -> Result<OnlinePlaylistCoverDto, ClientError> {
        let command = RpcCommand::OnlinePlaylistCover {
            playlist_id,
            url: url.map(str::to_string),
            refresh,
        };
        let result = self.request(command);
        expect_online_variant(result, "online_playlist_cover", |r| match r {
            RpcResult::OnlinePlaylistCover(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_cleanup_cache`: evict by size/age + orphan part cleanup.
    pub fn online_cleanup_cache(&mut self) -> Result<OnlineCacheReportDto, ClientError> {
        let result = self.request(RpcCommand::OnlineCleanupCache);
        expect_online_variant(result, "online_cache_report", |r| match r {
            RpcResult::OnlineCacheReport(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_clear_cache`: clear cache/netease (keeps active tracks).
    pub fn online_clear_cache(&mut self) -> Result<OnlineCacheReportDto, ClientError> {
        let result = self.request(RpcCommand::OnlineClearCache);
        expect_online_variant(result, "online_cache_report", |r| match r {
            RpcResult::OnlineCacheReport(value) => Ok(value),
            other => Err(other),
        })
    }

    /// `online_clear_downloads`: clear downloads/netease. `confirm` must be
    /// true; the UI is responsible for collecting explicit user confirmation.
    pub fn online_clear_downloads(
        &mut self,
        confirm: bool,
    ) -> Result<OnlineCacheReportDto, ClientError> {
        let result = self.request(RpcCommand::OnlineClearDownloads { confirm });
        expect_online_variant(result, "online_downloads_cleared", |r| match r {
            RpcResult::OnlineDownloadsCleared(value) => Ok(value),
            other => Err(other),
        })
    }

    /// Wait for the next `library_updated` event (scan finished or roots
    /// changed). Ok(None) means the timeout elapsed. Other broadcast events
    /// received while waiting are discarded; callers that also need status
    /// events should drive `next_event` themselves and match
    /// `SessionEventKind::Library`.
    pub fn wait_for_library_update(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<LibraryUpdate>, ClientError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let remaining = match deadline {
                Some(limit) => {
                    let left = limit.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    Some(left)
                }
                None => None,
            };
            match self.next_event(remaining)? {
                Some(event) => {
                    if let SessionEventKind::Library(update) = event.kind {
                        return Ok(Some(update));
                    }
                }
                None => return Ok(None),
            }
        }
    }

    /// Wait for the next broadcast event. Ok(None) means the timeout elapsed;
    /// Err(Disconnected) means the server closed the connection.
    pub fn next_event(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<SessionEvent>, ClientError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            if let Some(reason) = &self.closed {
                return Err(ClientError::Disconnected {
                    session: self.session.clone(),
                    reason: reason.clone(),
                });
            }
            let incoming = match deadline {
                None => match self.inbox.recv() {
                    Ok(incoming) => incoming,
                    Err(_) => {
                        let reason = "connection closed".to_string();
                        self.closed = Some(reason.clone());
                        return Err(ClientError::Disconnected {
                            session: self.session.clone(),
                            reason,
                        });
                    }
                },
                Some(limit) => {
                    let remaining = limit.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        match self.inbox.try_recv() {
                            Ok(incoming) => incoming,
                            Err(TryRecvError::Empty) => return Ok(None),
                            Err(TryRecvError::Disconnected) => {
                                let reason = "connection closed".to_string();
                                self.closed = Some(reason.clone());
                                return Err(ClientError::Disconnected {
                                    session: self.session.clone(),
                                    reason,
                                });
                            }
                        }
                    } else {
                        match self.inbox.recv_timeout(remaining) {
                            Ok(incoming) => incoming,
                            Err(RecvTimeoutError::Timeout) => return Ok(None),
                            Err(RecvTimeoutError::Disconnected) => {
                                let reason = "connection closed".to_string();
                                self.closed = Some(reason.clone());
                                return Err(ClientError::Disconnected {
                                    session: self.session.clone(),
                                    reason,
                                });
                            }
                        }
                    }
                }
            };
            match incoming {
                Incoming::Message(ServerMessage::Event(event)) => return Ok(Some(event)),
                Incoming::Message(_) => continue,
                Incoming::Closed(reason) => {
                    let reason = reason.unwrap_or_else(|| "connection closed".to_string());
                    self.closed = Some(reason.clone());
                    return Err(ClientError::Disconnected {
                        session: self.session.clone(),
                        reason,
                    });
                }
            }
        }
    }

    /// Non-blocking event poll: Ok(None) when no event is queued.
    pub fn try_next_event(&mut self) -> Result<Option<SessionEvent>, ClientError> {
        self.next_event(Some(Duration::ZERO))
    }

    /// Collect all events that are immediately available.
    pub fn drain_events(&mut self) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        while let Ok(Some(event)) = self.try_next_event() {
            events.push(event);
        }
        events
    }

    /// Wait for the next spectrum frame. Other broadcast events received
    /// while waiting are preserved and stay queued in their original order.
    /// Ok(None) means the timeout elapsed.
    pub fn next_spectrum(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<Vec<f32>>, ClientError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut stash: Vec<SessionEvent> = Vec::new();
        loop {
            let remaining = match deadline {
                Some(limit) => {
                    let left = limit.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.restore_events(stash);
                        return Ok(None);
                    }
                    Some(left)
                }
                None => None,
            };
            match self.next_event(remaining) {
                Ok(Some(event)) => match event.kind {
                    SessionEventKind::Spectrum { bands } => {
                        self.restore_events(stash);
                        return Ok(Some(bands));
                    }
                    kind => stash.push(SessionEvent {
                        v: PROTOCOL_VERSION,
                        kind,
                    }),
                },
                Ok(None) => {
                    self.restore_events(stash);
                    return Ok(None);
                }
                Err(error) => {
                    self.restore_events(stash);
                    return Err(error);
                }
            }
        }
    }

    /// Collect every spectrum frame that is immediately available, keeping
    /// the other events queued in their original order.
    pub fn drain_spectrum(&mut self) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        let mut stash: Vec<SessionEvent> = Vec::new();
        while let Ok(Some(event)) = self.try_next_event() {
            match event.kind {
                SessionEventKind::Spectrum { bands } => out.push(bands),
                kind => stash.push(SessionEvent {
                    v: PROTOCOL_VERSION,
                    kind,
                }),
            }
        }
        self.restore_events(stash);
        out
    }

    /// Put events back at the front of the pending queue (original order).
    fn restore_events(&mut self, events: Vec<SessionEvent>) {
        for event in events.into_iter().rev() {
            self.pending.push_front(event);
        }
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}


/// Match an online RPC result variant, reporting the expected result name.
fn expect_online_variant<T>(
    result: Result<RpcResult, ClientError>,
    expected: &str,
    extract: impl FnOnce(RpcResult) -> Result<T, RpcResult>,
) -> Result<T, ClientError> {
    match result? {
        value => extract(value).map_err(|other| {
            ClientError::Protocol(format!("expected {expected} result, got {other:?}"))
        }),
    }
}

fn client_reader_loop(
    mut reader: BufReader<UnixStream>,
    inbox: Sender<Incoming>,
    session: String,
) {
    loop {
        match read_line_limited(&mut reader, MAX_MESSAGE_BYTES) {
            Ok(Some(line)) => match serde_json::from_str::<ServerMessage>(&line) {
                Ok(message) => {
                    if inbox.send(Incoming::Message(message)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = inbox.send(Incoming::Closed(Some(format!(
                        "invalid server message in session {session:?}: {e}"
                    ))));
                    break;
                }
            },
            Ok(None) => {
                let _ = inbox.send(Incoming::Closed(None));
                break;
            }
            Err(e) => {
                let _ = inbox.send(Incoming::Closed(Some(e.to_string())));
                break;
            }
        }
    }
}
