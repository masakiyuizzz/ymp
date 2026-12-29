//! Session daemon: RPC protocol, session actor, single-instance server,
//! client, snapshot persistence and lifecycle helpers (docs/ymp.md section 3).
//!
//! Module map:
//! - protocol: wire types, JSON Lines framing, constants, error/exit codes
//! - actor:    session actor/state machine + SessionBackend seam
//! - backend:  SessionBackend trait, BackendCommand/BackendEvent, placeholder
//! - spectrum: band analyser used by the daemon spectrum pump (UI events)
//! - server:   SessionServer (flock, socket, accept loop, broadcast, list_sessions)
//! - client:   SessionClient (handshake, request, event subscription)
//! - runtime:  daemon spawn/ensure helpers and --daemon-internal entry
//! - snapshot: atomic session snapshot read/write/recovery
//! - playlist: M3U8 playlist helpers used by the actor
//!
//! Public entry points for main.rs / cli.rs integration:
//! - SessionClient::connect(paths, session, ClientRole::Ctl|Ui)
//! - ServerOptions::new(...) / SessionServer::start(...) / server.stop()
//! - ensure_daemon_session(...) / spawn_daemon_session(...) / daemon_command(...)
//! - run_daemon_session_with_options(...) for --daemon-internal
//! - list_sessions(paths) for session discovery
#![allow(dead_code, unused_imports)]

mod actor;
pub mod backend;
pub mod client;
mod fsutil;
pub mod online;
mod playlist;
pub mod protocol;
pub mod runtime;
pub mod server;
pub mod snapshot;
pub mod spectrum;

pub use backend::{
    absolutize, BackendCommand, BackendEvent, BackendEventTx, PlaceholderBackend,
    SessionBackend,
};
pub use client::{ClientError, SessionClient};
pub use online::{
    auth_snapshot_dto, default_home_for_paths, expand_online_dir, online_notice_from_error,
    online_paths_from_config, online_quality, online_quality_from_config,
    online_settings_from_config, protocol_quality, provider_error_code, rpc_error_from_provider,
    AuthUpdate, CacheSweep, OnlineHost,
};
pub use spectrum::{Analyzer as SpectrumAnalyzer, SpectrumSettings};
pub use protocol::exit_code;
pub use protocol::{
    validate_session_name, ClientHello, ClientMessage, ClientRole, EqualizerDto, ErrorCode,
    HelloError, LibraryTrack, LibraryUpdate, LibraryView, Notice, NoticeKind, OnlineAccountInfo,
    OnlineAlbumDto, OnlineAlbumRefDto, OnlineAlbumSummaryDto, OnlineArtistDetailDto,
    OnlineArtistDto, OnlineArtistOrder, OnlineArtistSummaryDto, OnlineAudioDto,
    OnlineAuthSnapshotDto, OnlineAuthState, OnlineCacheReportDto, OnlineCachedAudioDto,
    OnlineCoverDto, OnlineDownloadDto, OnlineLikedSongsDto, OnlineLoginQrPollDto,
    OnlineLoginQrStartDto, OnlineLyricsDto, OnlineNoticeEvent, OnlinePage, OnlinePlaylistCoverDto,
    OnlinePlaylistDetailDto, OnlinePlaylistDto, OnlineSongLikeDto,
    OnlineProgressEvent, OnlineQuality, OnlineQrMatrixDto, OnlineQrPollState, OnlineQueueAction,
    OnlineQueueResult, OnlineSearchKind, OnlineSearchResultDto, OnlineStatusDto,
    OnlineTrackDto, OnlineTransferKind, OnlineTransferStage, OnlineVipHint, PlaybackState,
    PlaylistAction, PlaylistDetail, PlaylistEntry, PlaylistInfo, QueueAction, QueueEntry,
    QueueSnapshot, RpcCommand, RpcError, RpcResult, SecretString, SeekSpec, ServerHello,
    ServerMessage, SessionEvent, SessionEventKind, SessionInfo, SessionRequest, SessionResponse,
    ShutdownReason, StatusSnapshot, TrackInfo, VolumeSpec, MuteSpec, APP_VERSION,
    DEFAULT_SESSION_NAME, INTERNAL_DAEMON_FLAG, MAX_MESSAGE_BYTES, PROTOCOL_NAME,
    PROTOCOL_VERSION, SESSION_FLAG,
};
pub use runtime::{
    daemon_args, daemon_command, ensure_daemon_session, run_daemon_session,
    run_daemon_session_with_backend, run_daemon_session_with_options, spawn_daemon_session,
    EnsureOutcome, SpawnError, StartupPlay,
};
pub use server::{
    list_sessions, ServerError, ServerOptions, SessionServer, ShutdownHandle, SignalOutcome,
};
pub use snapshot::{
    load_snapshot, save_snapshot, snapshot_backup_path, SessionSnapshot, SnapshotLoad,
    SNAPSHOT_VERSION,
};

#[cfg(test)] mod tests;
